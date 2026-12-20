use super::{Action, Coordinator, Origin};
use crate::settings::{Settings, ShowSettings};
use agentor_desktop_model::{
    composer::Picker,
    settings::{Event, Props, RuleAction},
};
use agentor_runtime::permissions::PermissionRequests;
use gpui::{AppContext, Context, Entity, Window};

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
            self.open_settings(w, cx);
        }
    }

    fn open_settings(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.previous = w.focused(cx);
        let props = self.preferences(cx);
        let active = cx
            .try_global::<crate::ActiveMode>()
            .map(|m| m.0)
            .unwrap_or(crate::Mode::Off);
        let choice = crate::diagnostic_choice::Choice::new(
            Some(active),
            agentor_diagnostics::preference::saved(),
        );
        let settings = cx.new(|cx| Settings::new(props, choice, cx));
        self.update_rules(&settings, RuleAction::Refresh, cx);
        let diagnostics = settings.read(cx).diagnostics.clone();
        cx.subscribe(&diagnostics, |_, view, mode: &crate::Mode, cx| {
            let result = agentor_diagnostics::preference::save(*mode).map(|()| *mode);
            view.update(cx, |choice, cx| choice.confirm(result, cx));
        })
        .detach();
        cx.subscribe_in(&settings, w, |host, settings, event: &Event, w, cx| {
            match event {
                Event::Close => return host.close_settings(w, cx),
                Event::Rules(action) => return host.update_rules(settings, action.clone(), cx),
                Event::InspectRuns => return host.inspect_runs(w, cx),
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

    fn update_rules(
        &self,
        settings: &Entity<Settings>,
        action: RuleAction,
        cx: &mut Context<Self>,
    ) {
        let root = self.directory.clone();
        settings.update(cx, |view, cx| {
            view.sync_rules(None, cx);
            let load = cx.background_spawn(async move {
                let store = PermissionRequests::for_project(&root)?;
                match action {
                    RuleAction::Refresh => {}
                    RuleAction::Set(rule) => store.set_rule(rule)?,
                    RuleAction::Remove(rule) => store.remove_rule(&rule)?,
                }
                store.rules()
            });
            cx.spawn(async move |view, cx| {
                let result = load.await.map_err(|error| error.to_string());
                let _ = view.update(cx, |view, cx| view.sync_rules(Some(result), cx));
            })
            .detach();
        });
    }

    fn close_settings(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.execution = None;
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
