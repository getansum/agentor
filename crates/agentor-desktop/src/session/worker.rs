//! Desktop adapter for managed worker chats. Watches own no execution handles.
use super::*;
use agentor_desktop_model::activity::ToolDetail;
use agentor_protocol::PermissionRequest;
use agentor_runtime::{coordination::Coordination, team::AgentInstanceId};

#[derive(Clone, Default)]
pub struct AgentChatState {
    pub snapshot: Option<SessionSnapshot>,
    pub context: agentor_desktop_model::context::Props,
    pub tasks: agentor_desktop_model::tasks::Props,
    pub activity: Activity,
    pub live_tools: HashMap<String, [String; 2]>,
    pub requests: Vec<PermissionRequest>,
    pub error: Option<String>,
    pub coding: bool,
    pub available: bool,
    pub loading: bool,
}

pub(super) struct Watch {
    instance: SessionInstanceId,
    task: tokio::task::JoinHandle<()>,
    tools: Option<Arc<Vec<agentor_runtime::WorkerTool>>>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Action {
    pub(super) fn is_worker_chat(&self) -> bool {
        matches!(
            self,
            Self::WatchAgent(..)
                | Self::SendAgent(..)
                | Self::SendAgentImages(..)
                | Self::AnswerAgent(..)
                | Self::ResumeAgent(..)
                | Self::StopAgent(..)
                | Self::CancelAgentTask(..)
                | Self::ChangeAgentQueue(..)
                | Self::ResolveAgent(..)
        )
    }
}

fn project_activity(view: &agentor_runtime::coordination::AgentView) -> Activity {
    let restored = view
        .activity
        .restored()
        .into_iter()
        .flat_map(|history| history.entries())
        .filter_map(|entry| match entry {
            agentor_runtime::RestoredEntry::Tool(tool) => Some((
                tool.after,
                tool.label.clone(),
                tool.outcome,
                tool.details.as_ref().map(|detail| ToolDetail {
                    key: 0,
                    id: detail.id.clone(),
                    name: tool
                        .label
                        .split_whitespace()
                        .next()
                        .unwrap_or_default()
                        .into(),
                    arguments: detail.arguments.clone(),
                    result: detail.result.clone(),
                    diff: None,
                    summary: None,
                    images: detail.images.clone(),
                }),
            )),
            _ => None,
        });
    let mut activity = Activity::from_restored(restored);
    let mut cursor = Cursor::default();
    use agentor_protocol::Progress;
    for tool in view.activity.tools.iter() {
        cursor.record_at(
            &mut activity,
            Progress::ToolStarted {
                id: &tool.id,
                name: &tool.name,
                arguments_json: &tool.arguments,
            },
            tool.after,
            crate::activity::label,
        );
        if let Some(result) = &tool.result {
            cursor.record_at(
                &mut activity,
                Progress::ToolDetail {
                    id: &tool.id,
                    result,
                    diff: tool.diff.as_deref(),
                },
                tool.after,
                crate::activity::label,
            );
        }
        if !tool.images.is_empty() {
            cursor.record_at(
                &mut activity,
                Progress::ToolImages {
                    id: &tool.id,
                    images: &tool.images,
                },
                tool.after,
                crate::activity::label,
            );
        }
        if let Some(ok) = tool.outcome {
            cursor.record_at(
                &mut activity,
                Progress::ToolFinished {
                    id: &tool.id,
                    name: &tool.name,
                    ok,
                },
                tool.after,
                crate::activity::label,
            );
        }
        if tool.outcome.is_some() || tool.stopped {
            activity.end_turn();
        }
    }
    activity
}

impl Project {
    pub(super) fn refresh_agent_chats(&mut self) -> bool {
        let mut changed = false;
        for key in self.worker_watches.keys().cloned().collect::<Vec<_>>() {
            let instance = self.worker_watches[&key].instance;
            let id = AgentInstanceId(key.id.clone());
            let source = self.agent_owner(key.owner).and_then(|owner| {
                let coordination = owner.coordination();
                let view = coordination.agent_view(&id)?;
                if view.snapshot.instance_id != instance {
                    return Err("Agent changed".into());
                }
                let queue = coordination.agent_queue(&id, instance)?;
                let requests = owner
                    .permissions()
                    .subscribe_for_session(instance)
                    .snapshot();
                Ok((view, queue, requests))
            });
            let state = self.state.agent_chats.entry(key.clone()).or_default();
            let Ok((view, queue, requests)) = source else {
                state.available = false;
                state.loading = false;
                state.requests.clear();
                state.activity.waiting_permission = false;
                state.activity.working = false;
                state.error = Some("Agent is no longer available".into());
                self.worker_watches.remove(&key);
                changed = true;
                continue;
            };
            let Some(watch) = self.worker_watches.get_mut(&key) else {
                continue;
            };
            let rebuilt = watch
                .tools
                .as_ref()
                .is_none_or(|tools| !Arc::ptr_eq(tools, &view.activity.tools));
            if rebuilt {
                state.activity = project_activity(&view);
                watch.tools = Some(view.activity.tools.clone());
            }
            let queued: Vec<_> = view
                .pending
                .into_iter()
                .map(|input| QueuedMessage {
                    id: QueueId::Input(input.id),
                    text: input.text,
                    images: input.images.len(),
                })
                .chain(queue.into_iter().map(|(id, text, images)| QueuedMessage {
                    id: QueueId::FollowUp(id),
                    text,
                    images,
                }))
                .collect();
            let live_tools = view.live_tools.into_iter().collect();
            let requests: Vec<_> = requests
                .into_iter()
                .filter(|request| {
                    request.owner
                        == view
                            .snapshot
                            .active_command
                            .map(|command| (instance, command))
                })
                .collect();
            let context = view.context.map_or(
                agentor_desktop_model::context::Props::Pending {
                    window: view.context_window,
                },
                crate::context_bridge::report,
            );
            let tasks = agentor_desktop_model::tasks::Props::from_snapshot(&view.snapshot, |id| {
                view.task_labels.get(&id).cloned()
            });
            changed |= state.context != context
                || state.tasks != tasks
                || rebuilt
                || state.snapshot.as_ref() != Some(&view.snapshot)
                || state.activity.boundaries != view.activity.boundaries
                || state.activity.queued != queued
                || state.live_tools != live_tools
                || state.requests != requests
                || !state.available;
            state.activity.queued = queued;
            state.activity.boundaries = view.activity.boundaries;
            state.activity.waiting_permission = !requests.is_empty();
            state.activity.working = view.snapshot.active_command.is_some();
            state.context = context;
            state.tasks = tasks;
            state.requests = requests;
            state.live_tools = live_tools;
            state.snapshot = Some(view.snapshot);
            state.available = true;
            state.loading = false;
            state.coding = view.coding;
        }
        changed
    }

    pub(super) async fn handle_worker(
        &mut self,
        action: Action,
        wake: &mpsc::Sender<Notice>,
    ) -> Result<()> {
        match action {
            Action::WatchAgent(key, enable) => {
                if !enable {
                    self.worker_watches.remove(&key);
                    self.state.agent_chats.remove(&key);
                    return Ok(());
                }
                let mut changes = self
                    .agent_owner(key.owner)?
                    .coordination()
                    .watch_agent(&AgentInstanceId(key.id.clone()))?;
                let instance = changes.borrow_and_update().instance_id;
                let wake = wake.clone();
                let task = tokio::spawn(async move {
                    while changes.changed().await.is_ok() {
                        if wake.send(Notice::Worker).await.is_err() {
                            return;
                        }
                    }
                    let _ = wake.send(Notice::Worker).await;
                });
                self.state
                    .agent_chats
                    .insert(key.clone(), AgentChatState::default());
                self.worker_watches.insert(
                    key,
                    Watch {
                        instance,
                        task,
                        tools: None,
                    },
                );
            }
            Action::SendAgent(key, instance, text) => {
                let (coordination, id) = self.worker_target(&key, instance)?;
                coordination.send_agent(&id, instance, SessionCommand::Send(text))?;
            }
            Action::SendAgentImages(key, instance, text, attachments) => {
                let (coordination, id) = self.worker_target(&key, instance)?;
                let images = attachments
                    .iter()
                    .map(|attachment| match attachment {
                        Attachment::File(path) => self.media.import(path),
                        Attachment::Clipboard(bytes) => self.media.store(bytes),
                    })
                    .collect::<std::io::Result<Vec<_>>>()?;
                coordination.send_agent(
                    &id,
                    instance,
                    SessionCommand::SendImages { text, images },
                )?;
            }
            Action::AnswerAgent(key, instance, answer) => {
                let (coordination, id) = self.worker_target(&key, instance)?;
                coordination.continue_agent(&id, instance, SessionCommand::Answer(answer))?;
            }
            Action::ResumeAgent(key, instance) => {
                let (coordination, id) = self.worker_target(&key, instance)?;
                coordination.continue_agent(&id, instance, SessionCommand::Resume)?;
            }
            Action::CancelAgentTask(key, instance, task) => {
                let (coordination, id) = self.worker_target(&key, instance)?;
                let snapshot = coordination.agent_snapshot(&id)?;
                if snapshot.instance_id != instance || !snapshot.tasks.iter().any(|t| t.id == task)
                {
                    return Err("Agent task is no longer available".into());
                }
                cancel_task(&self.agent_owner(key.owner)?, task)?;
            }
            Action::StopAgent(key, instance) => {
                let (coordination, id) = self.worker_target(&key, instance)?;
                coordination.cancel_agent(&id, Some(instance)).await?;
            }
            Action::ChangeAgentQueue(key, instance, QueueId::FollowUp(sequence), text) => {
                let (coordination, id) = self.worker_target(&key, instance)?;
                coordination.change_agent_queue(&id, instance, sequence, text)?;
            }
            Action::ChangeAgentQueue(key, instance, QueueId::Input(sequence), text) => {
                let (coordination, id) = self.worker_target(&key, instance)?;
                coordination.change_agent_guidance(&id, instance, sequence, text)?;
            }
            Action::ResolveAgent(key, instance, request, response) => {
                let (coordination, id) = self.worker_target(&key, instance)?;
                let active = coordination.agent_snapshot(&id)?.active_command;
                let owner = self.agent_owner(key.owner)?;
                let permissions = owner.permissions();
                if !permissions
                    .subscribe_for_session(instance)
                    .snapshot()
                    .iter()
                    .any(|r| {
                        r.id == request
                            && r.owner.is_some()
                            && r.owner == active.map(|command| (instance, command))
                    })
                {
                    return Err("Permission request is no longer pending for this agent".into());
                }
                permissions.resolve_for_session(instance, request, response)?;
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    fn worker_target(
        &self,
        key: &Key,
        instance: SessionInstanceId,
    ) -> Result<(Coordination, AgentInstanceId)> {
        if self
            .worker_watches
            .get(key)
            .is_none_or(|watch| watch.instance != instance)
        {
            return Err("Agent changed".into());
        }
        Ok((
            self.agent_owner(key.owner)?.coordination(),
            AgentInstanceId(key.id.clone()),
        ))
    }
}
