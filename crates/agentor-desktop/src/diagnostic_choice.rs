use crate::{Mode, theme::*};
use agentor_diagnostics::preference;
#[cfg(test)]
use gpui::TestAppContext;
use gpui::{Context, EventEmitter, Window, div, prelude::*, px, rgb};
use gpui_component::{Selectable, button::Button};

pub struct Choice {
    active: Option<Mode>,
    saved: Option<Mode>,
    error: Option<String>,
}
impl EventEmitter<Mode> for Choice {}

impl Choice {
    pub fn example() -> Self {
        Self {
            active: Some(Mode::Standard),
            saved: Some(Mode::Off),
            error: None,
        }
    }

    pub fn new(active: Option<Mode>, saved: std::io::Result<Option<Mode>>) -> Self {
        Self {
            active,
            saved: saved.as_ref().ok().copied().flatten(),
            error: saved.err().map(|e| e.to_string()),
        }
    }

    pub fn confirm(&mut self, result: std::io::Result<Mode>, cx: &mut Context<Self>) {
        match result {
            Ok(mode) => {
                self.saved = Some(mode);
                self.error = None;
            }
            Err(e) => self.error = Some(format!("Cannot save diagnostics mode: {e}")),
        }
        cx.notify();
    }
}

impl Render for Choice {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let panel = div()
            .flex()
            .flex_col()
            .gap_2()
            .text_size(px(13.))
            .text_color(rgb(TEXT))
            .child(match self.active {
                Some(mode) => format!(
                    "This run: {} · Save for next CLI and Desktop launches:",
                    mode.name()
                ),
                None => "Choose local diagnostics for all projects in CLI and Desktop".to_owned(),
            })
            .child("Off: no recording. Standard: events and timing. Full: includes content.")
            .child(div().text_color(rgb(ACCENT)).child(preference::WARNING))
            .child(
                div().flex().gap_2().children(
                    [
                        ("Off", Mode::Off),
                        ("Standard", Mode::Standard),
                        ("Full", Mode::Full),
                    ]
                    .into_iter()
                    .map(|(label, mode)| {
                        Button::new(label)
                            .label(label)
                            .selected(self.saved == Some(mode))
                            .on_click(cx.listener(move |_, _, _, cx| cx.emit(mode)))
                    }),
                ),
            )
            .when_some(self.error.clone(), |panel, error| panel.child(error));
        if self.active.is_none() {
            div()
                .size_full()
                .bg(rgb(CANVAS))
                .flex()
                .items_center()
                .justify_center()
                .child(panel.w(px(500.)).p_4().bg(rgb(PANEL)).rounded_lg())
        } else {
            div().child(panel)
        }
    }
}

#[gpui::test]
fn failed_save_keeps_previous_selection(cx: &mut TestAppContext) {
    let view = cx.new(|_| Choice::example());
    view.update(cx, |choice, cx| {
        choice.confirm(Err(std::io::Error::other("read only")), cx);
        assert_eq!(choice.saved, Some(Mode::Off));
        assert!(choice.error.is_some());
        choice.confirm(Ok(Mode::Full), cx);
        assert_eq!(choice.saved, Some(Mode::Full));
        assert_eq!(choice.active, Some(Mode::Standard));
        assert!(choice.error.is_none());
    });
}
