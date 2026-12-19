use super::{Coordinator, workspace};
use crate::commands::{Palette, ShowCommands};
use agentor_desktop_model::commands::Command;
use gpui::{AppContext, Context, Window};

impl Coordinator {
    pub(super) fn toggle_commands(
        &mut self,
        _: &ShowCommands,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings.is_some() {
            self.close_settings(w, cx);
        }
        if self.palette.is_some() {
            self.finish(None, w, cx);
            return;
        }
        self.previous = w.focused(cx);
        let palette = cx.new(|cx| Palette::new(self.state.entries.clone(), w, cx));
        cx.subscribe_in(&palette, w, |host, _, command: &Option<Command>, w, cx| {
            host.finish(*command, w, cx)
        })
        .detach();
        palette.update(cx, |picker, cx| picker.focus(w, cx));
        self.palette = Some(palette);
        cx.notify();
    }
    pub(super) fn finish(
        &mut self,
        command: Option<Command>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette = None;
        cx.notify();
        if let Some(previous) = self.previous.take() {
            w.focus(&previous);
        }
        match command {
            None => {}
            Some(Command::Settings) => self.open_settings(w, cx),
            Some(Command::Project) => self.pick(cx),
            Some(Command::Sidebar) => self.shell(&workspace::Event::ToggleSidebar, w, cx),
            Some(Command::Notifications) => {
                self.shell(&workspace::Event::ToggleNotifications, w, cx)
            }
            Some(Command::Session(n)) => self.shell(&workspace::Event::OpenSession(n), w, cx),
            Some(Command::Activity) => self.shell(&workspace::Event::Activity(true), w, cx),
        }
    }
}
