//! Desktop adapter for managed worker chats. Watches own no execution handles.
use super::*;
use agentor_protocol::PermissionRequest;
use agentor_runtime::{coordination::Coordination, team::AgentInstanceId};

#[derive(Clone, Default)]
pub struct AgentChatState {
    pub view: Option<SessionView>,
    pub context: agentor_desktop_model::context::Props,
    pub tasks: agentor_desktop_model::tasks::Props,
    pub activity: Activity,
    pub live_tools: HashMap<String, [String; 2]>,
    pub requests: Vec<PermissionRequest>,
    pub error: Option<String>,
    pub coding: bool,
    pub archived: bool,
    pub available: bool,
    pub loading: bool,
}

pub(super) struct Watch {
    instance: SessionInstanceId,
    /// The worker's conversation, folded by `task` from its subscription.
    view: watch::Receiver<SessionView>,
    task: tokio::task::JoinHandle<()>,
}

impl Watch {
    #[cfg(test)]
    pub(super) fn instance(&self) -> SessionInstanceId {
        self.instance
    }

    fn open(coordination: &Coordination, id: &str, wake: mpsc::Sender<Notice>) -> Result<Self> {
        let mut subscription = coordination.subscribe_agent(&AgentInstanceId(id.into()))?;
        let Some(TimelineUpdate::Timeline(timeline)) = subscription.try_recv()? else {
            return Err("The agent did not deliver its timeline".into());
        };
        let mut current = SessionView::from(*timeline);
        let instance = current.state.instance_id;
        let (changed, view) = watch::channel(current.clone());
        let task = tokio::spawn(async move {
            while let Ok(Some(update)) = subscription.recv().await {
                current.apply(update);
                // Publish a burst once.
                while let Ok(Some(update)) = subscription.try_recv() {
                    current.apply(update);
                }
                changed.send_replace(current.clone());
                if wake.send(Notice::Worker).await.is_err() {
                    return;
                }
            }
            // The worker is closed: its state says so.
            let _ = wake.send(Notice::Worker).await;
        });
        Ok(Self {
            instance,
            view,
            task,
        })
    }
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

impl Project {
    pub(super) fn refresh_agent_chats(&mut self) -> bool {
        let mut changed = false;
        for key in self.worker_watches.keys().cloned().collect::<Vec<_>>() {
            let instance = self.worker_watches[&key].instance;
            let id = AgentInstanceId(key.id.clone());
            let source = self.agent_owner(key.owner).and_then(|owner| {
                let coordination = owner.coordination();
                let view = coordination.agent_view(&id)?;
                if view.state.instance_id != instance {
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
            let shown = self.worker_watches[&key].view.borrow().clone();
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
                    request.owner == view.state.active_command.map(|command| (instance, command))
                })
                .collect();
            let context = view.context.map_or(
                agentor_desktop_model::context::Props::Pending {
                    window: view.context_window,
                },
                crate::context_bridge::report,
            );
            let tasks = agentor_desktop_model::tasks::Props::new(&view.state, |id| {
                view.task_labels.get(&id).cloned()
            });
            let activity = Activity {
                queued,
                working: view.state.active_command.is_some(),
                waiting_permission: !requests.is_empty(),
                agents: Default::default(),
            };
            changed |= state.context != context
                || state.tasks != tasks
                || state.view.as_ref() != Some(&shown)
                || state.activity != activity
                || state.live_tools != live_tools
                || state.requests != requests
                || state.archived != view.archived
                || !state.available;
            state.activity = activity;
            state.context = context;
            state.tasks = tasks;
            state.requests = requests;
            state.live_tools = live_tools;
            state.view = Some(shown);
            state.available = true;
            state.loading = false;
            state.coding = view.coding;
            state.archived = view.archived;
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
                let coordination = self.agent_owner(key.owner)?.coordination();
                let watch = Watch::open(&coordination, &key.id, wake.clone())?;
                self.state
                    .agent_chats
                    .insert(key.clone(), AgentChatState::default());
                self.worker_watches.insert(key, watch);
            }
            Action::SendAgent(key, instance, text) => {
                let (coordination, id) = self.worker_target(&key, instance)?;
                coordination.send_agent(&id, instance, SessionCommand::Send(text))?;
            }
            Action::SendAgentImages(key, instance, text, attachments) => {
                let (coordination, id) = self.worker_target(&key, instance)?;
                let request = attachment_command(
                    &self.media,
                    text,
                    &attachments,
                    self.state.media_root.as_deref(),
                )?;
                coordination.send_agent(&id, instance, request)?;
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
                let state = coordination.agent_view(&id)?.state;
                if state.instance_id != instance || !state.tasks.iter().any(|t| t.id == task) {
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
                let active = coordination.agent_view(&id)?.state.active_command;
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
