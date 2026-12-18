//! Per-window wiring. Only this adapter translates UI events into runtime commands.
#[cfg(test)]
mod tests;
use crate::{
    composer::{self, Composer},
    conversation::Conversation,
    layout::{self, Layout},
    session::{self, Action, State},
    sessions::{self, Sessions},
    workspace::{self, Panel, Workspace},
};
use agentor_desktop_model::{Delivery, Origin};
use gpui::{prelude::*, *};
use std::path::PathBuf;
use tokio::sync::mpsc;

pub struct Coordinator {
    view: Entity<Workspace>,
    directory: PathBuf,
    recent: Vec<PathBuf>,
    layout: Layout,
    actions: mpsc::Sender<Action>,
    delivery: Delivery,
    state: State,
    notice: Option<String>,
}

pub fn connect(directory: PathBuf, w: &mut Window, cx: &mut Context<Coordinator>) -> Coordinator {
    let layout = layout::load(&directory);
    let recent = layout::recent()
        .into_iter()
        .filter(|p| p != &directory && p.is_dir())
        .take(4)
        .collect();
    let (actions, mut updates) = session::connect(directory.clone());
    cx.spawn_in(w, async move |host, cx| {
        loop {
            let state = updates.borrow_and_update().clone();
            if host
                .update_in(cx, |host, w, cx| host.receive(state, w, cx))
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
    Coordinator::bind(directory, recent, layout, actions, w, cx)
}

impl Render for Coordinator {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.view.clone()
    }
}

impl Coordinator {
    fn bind(
        directory: PathBuf,
        recent: Vec<PathBuf>,
        layout: Layout,
        actions: mpsc::Sender<Action>,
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
                    recent: recent.clone(),
                    tabs: layout.tabs.clone(),
                    ..Default::default()
                },
                w,
                cx,
            )
        });
        let conversation = cx.new(|_| Conversation::default());
        let composer = cx.new(|cx| Composer::new(Default::default(), w, cx));
        cx.subscribe_in(&composer, w, |host, _, event, w, cx| {
            use composer::Event::*;
            let action = match event.clone() {
                Send(text, images) => Action::Send(text, images),
                Stop => Action::Stop,
                Model(name) => Action::Model(name),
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
            label: "Opening project…",
            attention: false,
            error: None,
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
        });
        cx.subscribe_in(&view, w, |host, _, event, w, cx| host.shell(event, w, cx))
            .detach();
        Self {
            view,
            directory,
            recent,
            layout,
            actions,
            delivery: Delivery::default(),
            state: State::default(),
            notice: None,
        }
    }
    fn navigate(&mut self, event: sessions::Event, w: &mut Window, cx: &mut Context<Self>) {
        use sessions::Event::*;
        let action = match event {
            Switch(n) => Action::Switch(n),
            Create(name, fork) => Action::Create(name, fork),
            Rename(name) => Action::Rename(name),
            Delete(n) => Action::Delete(n),
            Refresh => Action::Refresh,
            Toggle => return self.shell(&workspace::Event::ToggleSidebar, w, cx),
            OpenProject(path) => return self.open(path, cx),
            Changed => return self.sync(None, w, cx),
        };
        self.dispatch(action, Origin::Navigation, w, cx);
    }
    fn shell(&mut self, event: &workspace::Event, w_unused: &mut Window, cx: &mut Context<Self>) {
        let _ = w_unused;
        use workspace::Event::*;
        match event {
            ToggleSidebar => self.layout.sidebar = !self.layout.sidebar,
            Activity(visible) => self.layout.activity = Some(*visible),
            Resize { left, right } => {
                if let Some(width) = left {
                    self.layout.left = width.clamp(160., 440.);
                }
                if let Some(width) = right {
                    self.layout.right = width.clamp(210., 600.);
                }
            }
            PickProject => return self.pick(cx),
        }
        self.refresh_panel(cx);
    }
    fn open(&self, path: PathBuf, cx: &mut App) {
        if path != self.directory {
            crate::open_project(path, cx);
        }
    }
    fn pick(&mut self, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open project".into()),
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
                    Ok(path) => host.open(path, cx),
                    Err(error) => {
                        host.notice = Some(error);
                        host.refresh_panel(cx);
                    }
                });
            }
        })
        .detach();
    }
    fn dispatch(&mut self, action: Action, origin: Origin, w: &mut Window, cx: &mut Context<Self>) {
        if self.delivery.pending() {
            return;
        }
        let failed = match self.actions.try_send(action) {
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
    fn receive(&mut self, mut state: State, w: &mut Window, cx: &mut Context<Self>) {
        let origin = self.delivery.receive(state.ack);
        let success = state.error.is_none();
        let follow = origin == Some(Origin::Submit) && success;
        let inspector = self.view.read(cx).inspector.clone();
        let props = crate::inspector::Props::from_snapshot(
            state.snapshot.as_ref(),
            state.requests.clone(),
            state.activity.clone(),
            state.agents.clone(),
            state.context.clone(),
        );
        let attention = props.attention();
        inspector.update(cx, |panel, cx| panel.sync(props, cx));
        self.view
            .update(cx, |view, _| view.panel.attention = attention);
        let conversation = self.view.read(cx).conversation.clone();
        conversation.update(cx, |view, cx| {
            view.sync(state.current, state.snapshot.take(), follow, cx)
        });
        self.state = state;
        self.sync(
            (origin == Some(Origin::Navigation)).then_some(success),
            w,
            cx,
        );
    }
    fn sync(&mut self, ack: Option<bool>, w: &mut Window, cx: &mut Context<Self>) {
        let pending = self.delivery.pending();
        let state = &self.state;
        let view = self.view.read(cx);
        let sessions = view.sessions.clone();
        let composer = view.composer.clone();
        view.inspector
            .clone()
            .update(cx, |panel, cx| panel.set_pending(pending, cx));
        let props = sessions::Props {
            directory: self.directory.clone(),
            recent: self.recent.clone(),
            entries: state.entries.clone(),
            current: state.current,
            pending,
            ..Default::default()
        };
        sessions.update(cx, |view, cx| view.sync(props, ack, cx));
        let nav = sessions.read(cx);
        self.layout.tabs = nav.open_tabs().to_vec();
        let props = composer::Props {
            current: state.current,
            sessions: state.entries.iter().map(|e| e.number).collect(),
            busy: state.busy,
            enabled: state.current.is_some()
                && !pending
                && !nav.editing()
                && !self.layout.tabs.is_empty(),
            mode: state.mode.clone(),
            model: state.model.clone(),
            profile: state.profile.clone(),
            models: state.models.clone(),
            profiles: state.profiles.clone(),
            ack: state.ack,
            error: state.error.is_some(),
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
            panel.error = self.notice.clone().or_else(|| state.error.clone());
            panel.show_dialog = state.current.is_some() && !self.layout.tabs.is_empty();

            panel.label = if panel.error.is_some() {
                "Error"
            } else if state.current.is_none() {
                "Opening project…"
            } else if state.busy {
                "Running…"
            } else {
                "Ready"
            };
            cx.notify();
        });
    }
}
