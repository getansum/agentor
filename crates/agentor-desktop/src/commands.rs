//! Window-local command picker. Execution belongs to the coordinator.
use crate::theme::*;
use agentor_desktop_model::{
    commands::{Command, search},
    contracts::Entry,
};
use gpui::{prelude::*, *};
use gpui_component::input::{Input, InputEvent, InputState};

actions!(
    desktop,
    [
        ShowCommands,
        ShowSettings,
        CloseSettings,
        NextCommand,
        PreviousCommand,
        AcceptCommand,
        CancelCommands
    ]
);
pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-k", ShowCommands, None),
        KeyBinding::new("ctrl-,", ShowSettings, None),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-,", ShowSettings, None),
        KeyBinding::new("escape", CloseSettings, Some("DesktopSettings")),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-k", ShowCommands, None),
        KeyBinding::new("down", NextCommand, Some("CommandSearch")),
        KeyBinding::new("up", PreviousCommand, Some("CommandSearch")),
        KeyBinding::new("enter", AcceptCommand, Some("CommandSearch")),
        KeyBinding::new("escape", CancelCommands, Some("CommandSearch")),
    ]);
}
pub struct Palette {
    input: Entity<InputState>,
    entries: Vec<Entry>,
    results: Vec<(String, Command)>,
    selected: usize,
    scroll: ScrollHandle,
}
impl EventEmitter<Option<Command>> for Palette {}
impl Palette {
    pub fn new(entries: Vec<Entry>, w: &mut Window, cx: &mut Context<Self>) -> Self {
        let input =
            cx.new(|cx| InputState::new(w, cx).placeholder("Search commands and sessions…"));
        cx.subscribe(&input, |this, source, event, cx| {
            if matches!(event, InputEvent::Change) {
                this.results = search(&this.entries, &source.read(cx).value());
                this.selected = 0;
                this.scroll.set_offset(point(px(0.), px(0.)));
                cx.notify();
            }
        })
        .detach();
        Self {
            input,
            results: search(&entries, ""),
            entries,
            selected: 0,
            scroll: ScrollHandle::new(),
        }
    }
    pub fn focus(&self, w: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(w, cx));
    }
    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        if !self.results.is_empty() {
            self.selected =
                (self.selected as isize + delta).rem_euclid(self.results.len() as isize) as usize;
            self.scroll.scroll_to_item(self.selected);
            cx.notify();
        }
    }
}
impl Render for Palette {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut rows = div()
            .id("command-results")
            .max_h(px(280.))
            .overflow_y_scroll()
            .track_scroll(&self.scroll);
        for (i, (label, command)) in self.results.iter().enumerate() {
            let command = *command;
            rows = rows.child(
                row(30.)
                    .id(("command", i))
                    .px_2()
                    .cursor_pointer()
                    .when(i == self.selected, |s| s.bg(rgb(SELECTED)))
                    .hover(|s| s.bg(rgb(RAISED)))
                    .child(div().truncate().child(label.clone()))
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(Some(command)))),
            );
        }
        if self.results.is_empty() {
            rows = rows.child(div().p_2().child("No matching commands"));
        }
        div()
            .w_full()
            .max_w(px(520.))
            .p_2()
            .rounded_md()
            .bg(rgb(PANEL))
            .border_1()
            .border_color(rgb(EDGE))
            .text_color(rgb(TEXT))
            .text_size(px(13.))
            .key_context("CommandSearch")
            .capture_action(cx.listener(|this, _: &PreviousCommand, _, cx| this.step(-1, cx)))
            .capture_action(cx.listener(|this, _: &NextCommand, _, cx| this.step(1, cx)))
            .capture_action(cx.listener(|this, _: &AcceptCommand, _, cx| {
                if let Some((_, command)) = this.results.get(this.selected) {
                    cx.emit(Some(*command));
                }
            }))
            .capture_action(cx.listener(|_, _: &CancelCommands, _, cx| cx.emit(None)))
            .child(Input::new(&self.input))
            .child(rows)
            .child(
                row(24.)
                    .text_color(rgb(DIM))
                    .child("↑ ↓  Navigate     Enter  Run     Esc  Close"),
            )
    }
}
