//! Per-window wiring. Only this adapter translates UI events into runtime commands.
mod folders;
pub use folders::Folders;
use folders::Navigation;
#[cfg(test)]
mod tests;
use crate::{
    agent_chat,
    composer::{self, Composer},
    conversation::Conversation,
    layout::{self, Layout},
    session::{self, Action, State},
    sessions::{self, Sessions},
    workspace::{self, Panel, Workspace},
};
use agentor_desktop_model::{Delivery, Origin};
use agentor_protocol::{OperatorCommand, TrustCommand, TrustScope};
use gpui::*;
use std::path::PathBuf;
use tokio::sync::mpsc;

pub struct Coordinator {
    view: Entity<Workspace>,
    directory: PathBuf,
    layout: Layout,
    actions: Option<mpsc::Sender<Action>>,
    modes: Option<mpsc::UnboundedSender<session::ModeSelection>>,
    remote_rename_pending: bool,
    trust_prompt_pending: bool,
    agent_send: Option<Entity<agent_chat::Chat>>,
    delivery: Delivery,
    state: State,
    // The conversation owns the transcript; keep the saved identity for window focus.
    session_id: Option<String>,
    notice: Option<String>,
    workspace_files: Option<std::sync::Arc<Vec<String>>>,
}

fn connect(
    directory: PathBuf,
    selection: agentor_runtime::interactive::LaunchSession,
    w: &mut Window,
    cx: &mut Context<Coordinator>,
) -> Coordinator {
    let layout = layout::load(&directory);
    let restoring = matches!(
        &selection,
        agentor_runtime::interactive::LaunchSession::Restore { .. }
    );
    let (actions, modes, mut updates) = session::connect(directory.clone(), selection);
    cx.spawn_in(w, async move |host, cx| {
        loop {
            let state = updates.borrow_and_update().clone();
            if host
                .update_in(cx, |host, w, cx| {
                    if restoring
                        && state.current.is_none()
                        && let Some(error) = state.error.clone()
                    {
                        cx.emit(Navigation::RestoreFailed(error));
                    }
                    host.receive(state, w, cx);
                })
                .is_err()
            {
                break;
            }
            if updates.changed().await.is_err() {
                break;
            }
        }
    })
    .detach();
    let mut coordinator = Coordinator::bind(directory, layout, actions, w, cx);
    coordinator.modes = Some(modes);
    coordinator
}

impl Render for Coordinator {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.view.clone()
    }
}

impl Coordinator {
    fn bind(
        directory: PathBuf,
        layout: Layout,
        actions: impl Into<Option<mpsc::Sender<Action>>>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let project = directory
            .file_name()
            .unwrap_or(directory.as_os_str())
            .to_string_lossy()
            .into_owned();
        let sessions = cx.new(|cx| {
            Sessions::new(
                sessions::Props {
                    directory: directory.clone(),
                    ..Default::default()
                },
                w,
                cx,
            )
        });
        let conversation = cx.new(|_| Conversation::default());
        cx.subscribe_in(
            &conversation,
            w,
            |host, _, event: &crate::conversation::QueueAction, w, cx| {
                host.dispatch(Action::Queue(event.clone()), Origin::Other, w, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &conversation,
            w,
            |host, conversation, event: &crate::conversation::Rewind, w, cx| {
                use crate::conversation::RewindKind::*;
                if host.delivery.pending()
                    || host.trust_prompt_pending
                    || host.remote_rename_pending
                    || host.state.current != Some(event.session)
                {
                    conversation.update(cx, |view, cx| view.rewind_finished(false, cx));
                    return;
                }
                let rewind = match &event.kind {
                    Before => session::Rewind::Before,
                    Through => session::Rewind::Through,
                    EditReply { text } => session::Rewind::EditReply { text: text.clone() },
                    Edit { text, images } => session::Rewind::Edit {
                        text: text.clone(),
                        images: images.clone(),
                    },
                };
                host.dispatch(
                    Action::Rewind(event.session, event.anchor, rewind),
                    Origin::Rewind,
                    w,
                    cx,
                );
                if !host.delivery.pending() {
                    conversation.update(cx, |view, cx| view.rewind_finished(false, cx));
                }
            },
        )
        .detach();
        cx.subscribe_in(
            &conversation,
            w,
            |host, _, event: &crate::conversation::OpenRewindSource, w, cx| {
                if let Some(branch) = host.state.current {
                    host.dispatch(
                        Action::OpenRewindSource(branch, event.0),
                        Origin::Navigation,
                        w,
                        cx,
                    );
                }
            },
        )
        .detach();
        cx.subscribe_in(
            &conversation,
            w,
            |host, _, event: &crate::conversation::OpenSubagent, w, cx| {
                host.open_agent(event.0.clone(), w, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &conversation,
            w,
            |host, _, event: &crate::conversation::DismissRecovery, w, cx| {
                host.dispatch(Action::DismissRecovery(event.0), Origin::Other, w, cx);
            },
        )
        .detach();
        let composer = cx.new(|cx| Composer::new(Default::default(), w, cx));
        cx.subscribe_in(&composer, w, |host, _, event, w, cx| {
            use composer::Event::*;
            let action = match event.clone() {
                Send(text, images) => Action::Send(text, images),
                Command(OperatorCommand::Trust(TrustCommand::Grant(scope))) => {
                    host.confirm_trust(scope, w, cx);
                    return;
                }
                Command(command) => {
                    let Some(session) = host.state.current else {
                        return;
                    };
                    Action::Command(session, command)
                }
                Stop => Action::Stop,
                Mode(mode) => {
                    use agentor_desktop_model::composer::Mode as Choice;
                    use agentor_runtime::PermissionMode as Policy;
                    if let (Some(modes), Some(number)) = (&host.modes, host.state.current) {
                        let mode = match mode {
                            Choice::ReadOnly => Policy::ReadOnly,
                            Choice::ReadWrite => Policy::ReadWrite,
                            Choice::Bypass => Policy::Bypass,
                        };
                        let _ = modes.send(session::ModeSelection { number, mode });
                    }
                    return;
                }
                Model(name) => Action::Model(name),
                DefaultModel(change) => Action::ChangeDefaultModel(change),
                Profile(name) => Action::Profile(name),
            };
            let origin = if matches!(action, Action::Send(..)) {
                Origin::Submit
            } else {
                Origin::Other
            };
            host.dispatch(action, origin, w, cx);
        })
        .detach();
        cx.subscribe_in(&sessions, w, |host, _, event, w, cx| {
            host.navigate(event.clone(), w, cx)
        })
        .detach();
        let panel = Panel {
            project,
            layout: layout.clone(),
            attention: vec![],
            notification: None,
            error: None,
            notice: None,
            show_dialog: false,
        };
        let inspector = cx.new(|cx| crate::inspector::Inspector::new(w, cx));
        cx.subscribe_in(
            &inspector,
            w,
            |host, _, event: &crate::inspector::Event, w, cx| {
                use crate::inspector::Event;
                let action = match event.clone() {
                    Event::Resolve(event) => Action::Resolve(event.id, event.response),
                    Event::Answer(answer) => Action::Answer(answer),
                    Event::NextModel(decision) => Action::NextModel(decision),
                    Event::DefaultModel(decision) => Action::DecideDefaultModel(decision),
                    Event::CancelTask(id) => Action::CancelTask(id),
                    Event::Agent(agentor_desktop_model::agents::Event::Inspect(id)) => {
                        return host.open_agent(id, w, cx);
                    }
                    Event::Agent(event) => Action::Agent(event),
                };
                host.dispatch(action, Origin::Other, w, cx);
            },
        )
        .detach();
        let view = cx.new(|_| Workspace {
            inspector,
            sessions,
            conversation,
            composer,
            panel,
            agent_tabs: Vec::new(),
            active_agent: None,
            resize_preview: None,
        });
        cx.subscribe_in(&view, w, |host, _, event, w, cx| host.shell(event, w, cx))
            .detach();
        Self {
            view,
            directory,
            layout,
            actions: actions.into(),
            modes: None,
            remote_rename_pending: false,
            trust_prompt_pending: false,
            agent_send: None,
            delivery: Delivery::default(),
            state: State::default(),
            session_id: None,
            notice: None,
            workspace_files: None,
        }
    }
    fn open_agent(&mut self, id: String, w: &mut Window, cx: &mut Context<Self>) {
        let Some(owner) = self.state.current else {
            return;
        };
        let key = agent_chat::Key { owner, id };
        if self.view.read(cx).agent_tabs.iter().any(|(k, _)| k == &key) {
            self.set_active_agent(Some(key), cx);
            return;
        }
        let chat = cx.new(|cx| agent_chat::Chat::new(w, cx));
        let target = key.clone();
        cx.subscribe_in(&chat, w, move |host, chat, event, w, cx| {
            use agent_chat::{Command, Event};
            let key = target.clone();
            let action = match event {
                Event::Watch => Action::WatchAgent(key, true),
                Event::Run(instance, command) => match command.clone() {
                    Command::Send(text, images) if images.is_empty() => {
                        Action::SendAgent(key, *instance, text)
                    }
                    Command::Send(text, images) => {
                        Action::SendAgentImages(key, *instance, text, images)
                    }
                    Command::Answer(answer) => Action::AnswerAgent(key, *instance, answer),
                    Command::Resolve(id, response) => {
                        Action::ResolveAgent(key, *instance, id, response)
                    }
                    Command::Resume => Action::ResumeAgent(key, *instance),
                    Command::Stop => Action::StopAgent(key, *instance),
                    Command::CancelTask(id) => Action::CancelAgentTask(key, *instance, id),
                    Command::Queue(id, text) => Action::ChangeAgentQueue(key, *instance, id, text),
                },
            };
            host.dispatch_agent(action, chat.clone(), w, cx);
        })
        .detach();
        self.view.update(cx, |view, cx| {
            view.agent_tabs.push((key.clone(), chat.clone()));
            cx.notify();
        });
        self.set_active_agent(Some(key.clone()), cx);
        self.dispatch_agent(Action::WatchAgent(key, true), chat, w, cx);
    }

    fn set_active_agent(&self, key: Option<crate::agent_chat::Key>, cx: &mut Context<Self>) {
        self.view.update(cx, |view, cx| {
            if let Some(key) = &key {
                let sessions = view.sessions.read(cx);
                let Some(index) = view
                    .agent_tabs
                    .iter()
                    .filter(|(tab, _)| Some(tab.owner) == sessions.current())
                    .position(|(tab, _)| tab == key)
                else {
                    return;
                };
                sessions.reveal_tab(index);
            }
            view.active_agent = key;
            cx.notify();
        });
    }

    fn focus_composer(&self, w: &mut Window, cx: &mut Context<Self>) {
        if self.state.current.is_some() {
            self.view
                .read(cx)
                .composer
                .clone()
                .update(cx, |composer, cx| composer.focus(w, cx));
        }
    }

    fn navigate(&mut self, event: sessions::Event, w: &mut Window, cx: &mut Context<Self>) {
        use sessions::Event::*;
        let action = match event {
            Switch(n) => Action::Switch(n),
            ShowMain => {
                self.set_active_agent(None, cx);
                self.sync(None, w, cx);
                return self.focus_composer(w, cx);
            }

            Rename(path, n, name) if path == self.directory => Action::Rename(n, name),
            Rename(path, n, name) => return cx.emit(Navigation::Rename(path, n, name)),
            Delete(path, n) if path == self.directory => Action::Delete(n),
            Delete(path, n) => return cx.emit(Navigation::Delete(path, n)),
            PickFolder => return self.pick(cx),
            RemoveFolder(path) => return cx.emit(Navigation::RemoveFolder(path)),
            NewSession(path) => return cx.emit(Navigation::NewSession(path)),
            OpenSaved(path, number) => return cx.emit(Navigation::OpenSaved(path, number)),
            Changed => return self.sync(None, w, cx),
        };
        self.dispatch(action, Origin::Navigation, w, cx);
    }
    fn shell(&mut self, event: &workspace::Event, w: &mut Window, cx: &mut Context<Self>) {
        use workspace::Event::*;
        match event {
            ShowMainChat => {
                self.set_active_agent(None, cx);
                return;
            }
            ReviewAgent(key) => {
                if self.state.current == Some(key.owner) {
                    self.open_agent(key.id.clone(), w, cx);
                }
                return;
            }
            SelectAgent(key) => {
                self.set_active_agent(Some(key.clone()), cx);
                return;
            }
            CloseAgent(key) => {
                if self.delivery.pending() {
                    return;
                }
                if !self
                    .view
                    .read(cx)
                    .agent_tabs
                    .iter()
                    .any(|(tab, _)| tab == key)
                {
                    return;
                };
                self.view.update(cx, |view, cx| {
                    view.agent_tabs.retain(|(tab, _)| tab != key);
                    if view.active_agent.as_ref() == Some(key) {
                        view.active_agent = None;
                    }
                    cx.notify();
                });
                self.dispatch(Action::WatchAgent(key.clone(), false), Origin::Other, w, cx);
                return;
            }
            OpenSession(number) => {
                self.set_active_agent(None, cx);
                let sessions = self.view.read(cx).sessions.clone();
                sessions.update(cx, |nav, cx| nav.select(*number, cx));
                return;
            }
            DismissNotification(number) => {
                self.dispatch(Action::DismissNotification(*number), Origin::Other, w, cx);
                return;
            }
            ToggleSidebar => self.layout.sidebar = !self.layout.sidebar,
            Activity(visible) => self.layout.activity = Some(*visible),
            Resize(side, width) => self.layout.resize(*side, *width),
        }
        self.refresh_panel(cx);
    }
    fn pick(&mut self, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Add folder".into()),
        });
        cx.spawn(async move |host, cx| {
            let path = match paths.await {
                Ok(Ok(Some(mut paths))) => paths
                    .pop()
                    .map(|p| p.canonicalize().map_err(|e| e.to_string())),
                Ok(Ok(None)) => None,
                Ok(Err(e)) => Some(Err(e.to_string())),
                Err(e) => Some(Err(e.to_string())),
            };
            if let Some(result) = path {
                let _ = host.update(cx, |host, cx| match result {
                    Ok(path) => cx.emit(Navigation::Add(path)),
                    Err(error) => {
                        host.notice = Some(error);
                        host.refresh_panel(cx);
                    }
                });
            }
        })
        .detach();
    }
    fn confirm_trust(&mut self, scope: TrustScope, w: &mut Window, cx: &mut Context<Self>) {
        if self.trust_prompt_pending {
            return;
        }
        let (Some(instance), Some(number), Some(root)) = (
            self.state.instance,
            self.state.current,
            self.state.media_root.as_ref(),
        ) else {
            self.notice = Some("No active session.".into());
            self.sync(None, w, cx);
            return;
        };
        let duration = match scope {
            TrustScope::Session => format!("Only for session #{number} until exit."),
            TrustScope::Workspace => "For this workspace, including future launches.".into(),
        };
        let answer = w.prompt(
            PromptLevel::Warning,
            "Grant workspace trust?",
            Some(&format!(
                "{}\n{duration}\nGit filters, configured services and coding workers may execute project code. The access mode will not change.",
                root.display()
            )),
            &["Cancel", "Trust"],
            cx,
        );
        self.trust_prompt_pending = true;
        self.sync(None, w, cx);
        cx.spawn_in(w, async move |host, cx| {
            let confirmed = matches!(answer.await, Ok(1));
            let _ = host.update_in(cx, |host, w, cx| {
                host.trust_prompt_pending = false;
                if confirmed && host.state.instance == Some(instance) {
                    host.dispatch(
                        Action::GrantConfirmedTrust(instance, scope),
                        Origin::Other,
                        w,
                        cx,
                    );
                } else {
                    host.notice = Some(
                        if confirmed {
                            "Session changed."
                        } else {
                            "Trust unchanged."
                        }
                        .into(),
                    );
                    host.sync(None, w, cx);
                }
            });
        })
        .detach();
    }

    fn dispatch(&mut self, action: Action, origin: Origin, w: &mut Window, cx: &mut Context<Self>) {
        let Some(actions) = &self.actions else {
            return;
        };
        if self.delivery.pending() || self.trust_prompt_pending {
            return;
        }
        let failed = match actions.try_send(action) {
            Ok(()) => {
                self.delivery.sent(self.state.ack, origin);
                self.notice = None;
                false
            }
            Err(e) => {
                self.notice = Some(e.to_string());
                true
            }
        };
        self.sync(
            (failed && origin == Origin::Navigation).then_some(false),
            w,
            cx,
        );
    }
    fn dispatch_agent(
        &mut self,
        action: Action,
        chat: Entity<agent_chat::Chat>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let result =
            if self.delivery.pending() || self.remote_rename_pending || self.trust_prompt_pending {
                Err("Another action is being delivered. Try again shortly.".into())
            } else if let Some(actions) = &self.actions {
                actions.try_send(action).map_err(|e| e.to_string())
            } else {
                Err("The project is not connected.".into())
            };
        match result {
            Ok(()) => {
                self.delivery.sent(self.state.ack, Origin::Other);
                self.agent_send = Some(chat);
                self.sync(None, w, cx);
            }
            Err(error) => chat.update(cx, |chat, cx| chat.ack(Some(error), w, cx)),
        }
    }

    fn receive(&mut self, mut state: State, w: &mut Window, cx: &mut Context<Self>) {
        let origin = self.delivery.receive(state.ack);
        let success = state.error.is_none();
        if origin == Some(Origin::RemoteRename) {
            cx.emit(Navigation::RenameDone(state.error.clone()));
        }
        if origin.is_some()
            && let Some(chat) = self.agent_send.take()
        {
            chat.update(cx, |chat, cx| {
                chat.ack(state.agent_ack_error.clone(), w, cx)
            });
        }
        for (key, chat) in self.view.read(cx).agent_tabs.clone() {
            chat.update(cx, |chat, cx| {
                chat.set_media_root(state.media_root.clone(), cx);
                chat.sync(state.agent_chats.get(&key), self.delivery.pending(), w, cx)
            });
        }
        let follow = origin == Some(Origin::Submit) && success;
        let inspector = self.view.read(cx).inspector.clone();
        let props = crate::inspector::Props::new(
            state.view.as_ref().map(|view| &view.state.phase),
            state.requests.clone(),
            state.agents.clone(),
            state.context.clone(),
            std::mem::take(&mut state.goal),
            std::mem::take(&mut state.tasks),
        )
        .with_offers(state.offer.clone(), state.default_model_offer.clone());
        inspector.update(cx, |panel, cx| panel.sync(props, cx));
        let session_id = state
            .view
            .as_ref()
            .and_then(|view| view.state.session_id.clone());
        let identity_changed = self.session_id != session_id;
        self.session_id = session_id;
        let conversation = self.view.read(cx).conversation.clone();
        conversation.update(cx, |view, cx| {
            if origin == Some(Origin::Rewind) {
                view.rewind_finished(success, cx);
            }
            view.set_rewind_source(
                state
                    .rewind_source
                    .filter(|source| state.entries.iter().any(|entry| entry.number == *source)),
            );
            view.media_root.clone_from(&state.media_root);
            state.activity.agents = state.agents.clone();
            view.activity(std::mem::take(&mut state.activity));
            view.set_recovery(state.recovery);
            view.set_error(state.error.clone());
            view.live_tools = std::mem::take(&mut state.live_tools);
            view.sync(state.current, state.view.take(), follow, cx)
        });
        if self.state.entries != state.entries {
            cx.emit(Navigation::Changed);
        }
        let focus_changed = self.state.current != state.current;
        if focus_changed {
            self.set_active_agent(None, cx);
        }
        if self.state.media_root != state.media_root {
            self.workspace_files = None;
            if let Some(root) = state.media_root.clone() {
                let scan_root = root.clone();
                let scan = cx.background_spawn(async move {
                    agentor_runtime::file_mentions::catalog(&scan_root).unwrap_or_default()
                });
                cx.spawn_in(w, async move |host, cx| {
                    let files = scan.await;
                    let _ = host.update_in(cx, |host, w, cx| {
                        if host.state.media_root.as_ref() == Some(&root) {
                            host.workspace_files = Some(std::sync::Arc::new(files));
                            host.sync(None, w, cx);
                        }
                    });
                })
                .detach();
            }
        }
        self.state = state;
        if focus_changed || identity_changed {
            cx.emit(Navigation::FocusChanged);
        }
        self.sync(
            (origin == Some(Origin::Navigation)).then_some(success),
            w,
            cx,
        );
    }
    fn sync(&mut self, ack: Option<bool>, w: &mut Window, cx: &mut Context<Self>) {
        let pending =
            self.delivery.pending() || self.remote_rename_pending || self.trust_prompt_pending;
        let state = &self.state;
        let view = self.view.read(cx);
        let sessions = view.sessions.clone();
        let composer = view.composer.clone();
        view.inspector
            .clone()
            .update(cx, |panel, cx| panel.set_pending(pending, cx));
        let props = sessions::Props {
            directory: self.directory.clone(),

            entries: state.entries.clone(),
            current: state.current,
            pending,
            ..Default::default()
        };
        sessions.update(cx, |view, cx| view.sync(props, ack, cx));
        let nav = sessions.read(cx);
        let props = composer::Props {
            current: state.current,
            sessions: state.entries.iter().map(|e| e.number).collect(),
            busy: state.busy,
            commands: true,
            workspace_files: self.workspace_files.clone(),
            enabled: state.current.is_some() && !pending && !nav.editing(),
            mode_enabled: self.modes.is_some() && state.current.is_some(),
            mode: state.mode.clone(),
            model: state.model.clone(),
            profile: state.profile.clone(),
            models: state.models.clone(),
            profiles: state.profiles.clone(),
            effort: state.effort,
            default_model: state.default_model.clone(),
            ack: state.ack,
            error: state.error.is_some(),
            unsent: state.unsent.clone(),
            ..Default::default()
        };
        composer.update(cx, |editor, cx| editor.sync(props, w, cx));
        self.refresh_panel(cx);
    }
    fn refresh_panel(&mut self, cx: &mut Context<Self>) {
        let state = &self.state;
        if state.current.is_some()
            && self.view.read(cx).panel.layout != self.layout
            && let Err(e) = layout::save(&self.directory, &self.layout)
        {
            self.notice = Some(e.to_string());
        }
        self.view.update(cx, |view, cx| {
            let panel = &mut view.panel;
            panel.layout.clone_from(&self.layout);
            panel.attention.clone_from(&state.attention);
            panel.notification = state.inbox.banner().map(|banner| {
                let title = state
                    .entries
                    .iter()
                    .find(|entry| entry.number == banner.number)
                    .map(|entry| entry.title.clone());
                let title = match state.inbox.worker(banner.number, banner.outcome) {
                    Some(r) => Some(format!("{} · {}", r.agent, title.unwrap_or_default())),
                    None => title,
                };
                (banner, title)
            });
            panel.notice.clone_from(&state.notice);
            panel.error = self.notice.clone().or_else(|| {
                state
                    .current
                    .is_none()
                    .then(|| state.error.clone())
                    .flatten()
            });
            panel.show_dialog = state.current.is_some();

            cx.notify();
        });
    }
}
