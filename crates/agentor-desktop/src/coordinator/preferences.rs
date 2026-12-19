use super::{Action, Coordinator, Origin};
use crate::{commands::ShowSettings, settings::Settings};
use agentor_desktop_model::{
    composer::Picker,
    settings::{Event, Props},
};
use gpui::{AppContext, Context, Window};

impl Coordinator {
    fn preferences(&self, cx: &Context<Self>) -> Props {
        let panel = &self.view.read(cx).panel;
        let state = &self.state;
        Props {
            project: panel.project.clone(),
            sidebar: self.layout.sidebar,
            activity: self.layout.activity,
            notifications: self.layout.notifications,
            current: state.current.filter(|_| state.preview.is_none()),
            busy: state.busy,
            pending: self.delivery.pending(),
            mode: state.mode.clone(),
            model: state.model.clone(),
            models: state.models.clone(),
            profile: state.profile.clone(),
            profiles: state.profiles.clone(),
            error: panel.error.clone(),
        }
    }

    pub(super) fn toggle_settings(
        &mut self,
        _: &ShowSettings,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings.is_some() {
            self.close_settings(w, cx);
        } else {
            if self.palette.is_some() {
                self.finish(None, w, cx);
            }
            self.open_settings(w, cx);
        }
    }

    pub(super) fn open_settings(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.previous = w.focused(cx);
        let props = self.preferences(cx);
        let settings = cx.new(|cx| Settings::new(props, cx));
        cx.subscribe_in(&settings, w, |host, _, event: &Event, w, cx| {
            match event {
                Event::Close => return host.close_settings(w, cx),
                Event::Sidebar(on) => host.layout.sidebar = *on,
                Event::Notifications(on) => host.layout.notifications = *on,
                Event::Activity(value) => host.layout.activity = *value,
                Event::Choose(session, picker, value) => {
                    if host
                        .preferences(cx)
                        .accepts(*session, *picker, value.as_deref())
                    {
                        let action = match picker {
                            Picker::Model => Action::Model(value.clone()),
                            Picker::Profile => Action::Profile(value.clone()),
                        };
                        host.dispatch(action, Origin::Other, w, cx);
                    }
                    return;
                }
            }
            host.refresh_panel(cx);
        })
        .detach();
        settings.read(cx).focus(w);
        self.settings = Some(settings);
        cx.notify();
    }

    pub(super) fn close_settings(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.settings = None;
        if let Some(previous) = self.previous.take() {
            w.focus(&previous);
        }
        cx.notify();
    }

    pub(super) fn sync_settings(&self, cx: &mut Context<Self>) {
        if let Some(settings) = &self.settings {
            let props = self.preferences(cx);
            settings.update(cx, |settings, cx| settings.sync(props, cx));
        }
    }
}
