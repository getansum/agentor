//! Window-local command picker. Execution belongs to the coordinator.
#[cfg(test)]
mod tests;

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
const RESULT_HEIGHT: f32 = 30.;
const RESULTS_MAX_HEIGHT: f32 = 280.;

pub struct Palette {
    input: Entity<InputState>,
    entries: Vec<Entry>,
    results: Vec<(String, Command)>,
    selected: usize,
    scroll: UniformListScrollHandle,
    #[cfg(test)]
    rendered_rows: usize,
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
                // A new query also discards any pending reveal for the old results.
                this.scroll = UniformListScrollHandle::new();
                cx.notify();
            }
        })
        .detach();
        Self {
            input,
            results: search(&entries, ""),
            entries,
            selected: 0,
            scroll: UniformListScrollHandle::new(),
            #[cfg(test)]
            rendered_rows: 0,
        }
    }
    pub fn focus(&self, w: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(w, cx));
    }
    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        if !self.results.is_empty() {
            self.selected =
                (self.selected as isize + delta).rem_euclid(self.results.len() as isize) as usize;
            let strategy = if delta < 0 {
                ScrollStrategy::Top
            } else {
                ScrollStrategy::Bottom
            };
            self.scroll.scroll_to_item(self.selected, strategy);
            cx.notify();
        }
    }

    fn result_row(&mut self, i: usize, cx: &mut Context<Self>) -> Stateful<Div> {
        #[cfg(test)]
        {
            self.rendered_rows += 1;
        }
        let (label, command) = &self.results[i];
        let command = *command;
        row(RESULT_HEIGHT)
            .id(("command", i))
            .w_full()
            .px_2()
            .cursor_pointer()
            .when(i == self.selected, |s| s.bg(rgb(SELECTED)))
            .hover(|s| s.bg(rgb(RAISED)))
            .child(div().min_w_0().truncate().child(label.clone()))
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(Some(command))))
    }
}
impl Render for Palette {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.results.len();
        let rows = if count == 0 {
            div().p_2().child("No matching commands").into_any_element()
        } else {
            uniform_list(
                "command-results",
                count,
                cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                    range.map(|i| this.result_row(i, cx)).collect()
                }),
            )
            .w_full()
            .h(px((count as f32 * RESULT_HEIGHT).min(RESULTS_MAX_HEIGHT)))
            .track_scroll(self.scroll.clone())
            .into_any_element()
        };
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
            .capture_action(cx.listener(|this, _: &PreviousCommand, _, cx| {
                cx.stop_propagation();
                this.step(-1, cx);
            }))
            .capture_action(cx.listener(|this, _: &NextCommand, _, cx| {
                cx.stop_propagation();
                this.step(1, cx);
            }))
            .capture_action(cx.listener(|this, _: &AcceptCommand, _, cx| {
                // Enter belongs to the picker even when there is no result to accept.
                cx.stop_propagation();
                if let Some((_, command)) = this.results.get(this.selected) {
                    cx.emit(Some(*command));
                }
            }))
            .capture_action(cx.listener(|_, _: &CancelCommands, _, cx| {
                cx.stop_propagation();
                cx.emit(None);
            }))
            .child(Input::new(&self.input))
            .child(rows)
            .child(
                row(24.)
                    .text_color(rgb(DIM))
                    .child("↑ ↓  Navigate     Enter  Run     Esc  Close"),
            )
    }
}
