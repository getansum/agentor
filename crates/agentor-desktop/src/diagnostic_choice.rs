//! First-launch consent. The startup adapter owns persistence and recording.
use crate::{
    Mode,
    setup::{center, frame, option_card},
    theme::*,
};
use gpui::{prelude::*, *};
use gpui_component::{
    IconName,
    button::{Button, ButtonVariants},
};

pub struct Choice {
    selected: Mode,
    error: Option<String>,
}

pub struct Continue(pub Mode);
impl EventEmitter<Continue> for Choice {}

impl Default for Choice {
    fn default() -> Self {
        Self {
            selected: Mode::Full,
            error: None,
        }
    }
}

impl Choice {
    pub fn show_error(&mut self, error: &std::io::Error, cx: &mut Context<Self>) {
        self.error = Some(format!("Could not save your choice: {error}"));
        cx.notify();
    }
}

impl Render for Choice {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let choices = [
            (
                Mode::Off,
                "Off",
                "Do not save diagnostic reports.",
                IconName::EyeOff,
                MUTED,
            ),
            (
                Mode::Standard,
                "Normal",
                "Save events and timing, without message or file content.",
                IconName::ChartPie,
                ACCENT,
            ),
            (
                Mode::Full,
                "Full",
                "Save events and content for deeper troubleshooting.",
                IconName::File,
                AMBER,
            ),
        ];
        let (page, card) = frame(
            "diagnostics-startup",
            "STEP 1 OF 2  ·  DIAGNOSTICS",
            "Save diagnostics on this device?",
        );
        let card = card
                    .child(div().text_color(rgb(MUTED)).child("Diagnostics help troubleshoot issues. Reports stay on this device and are not sent automatically."))
                    .child(div().flex().flex_col().gap_2().children(choices.map(|(mode, title, description, symbol, tint)| {
                        option_card(title, description, symbol, tint, self.selected == mode)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.selected = mode;
                                this.error = None;
                                cx.notify();
                            }))
                    })))
                    .when(self.selected == Mode::Full, |el| el.child(
                        div().debug_selector(|| "diagnostics-warning".into()).flex().items_center().gap_2().rounded_md().bg(rgb(0x30271d)).px_3().py_2().text_size(px(13.))
                            .text_color(rgb(AMBER)).child(crate::ui::icon(IconName::TriangleAlert)).child(agentor_diagnostics::preference::WARNING)))
                    .when_some(self.error.clone(), |el, error| el.child(div().text_color(rgb(AMBER)).child(error)))
                    .child(div().flex().items_center().gap_4().justify_between().border_t_1().border_color(rgb(EDGE)).pt_3()
                        .child(div().text_size(px(12.)).text_color(rgb(DIM)).child("You can change this later from the CLI."))
                        .child(div().debug_selector(|| "diagnostics-continue".into()).flex_shrink_0()
                            .child(Button::new("diagnostics-continue").primary().label(match self.selected {
                                    Mode::Off => "Continue without recording",
                                    Mode::Standard => "Continue with Normal",
                                    Mode::Full => "Continue with Full",
                                })
                                .on_click(cx.listener(|this, _, _, cx| cx.emit(Continue(this.selected)))))));
        page.child(center(card))
    }
}

#[cfg(test)]
mod tests {
    use super::{Choice, Continue, Mode};
    use gpui::TestAppContext;
    use std::{cell::Cell, rc::Rc};

    #[gpui::test]
    fn full_recording_requires_confirmation(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let confirmed = Rc::new(Cell::new(None));
        let result = confirmed.clone();
        let (view, cx) = cx.add_window_view(|window, cx| {
            let view = cx.entity();
            window
                .subscribe(&view, cx, move |_, event: &Continue, _, _| {
                    result.set(Some(event.0));
                })
                .detach();
            Choice::default()
        });
        cx.run_until_parked();
        cx.update(|_, cx| assert_eq!(view.read(cx).selected, Mode::Full));
        assert!(cx.debug_bounds("diagnostics-warning").is_some());
        assert_eq!(confirmed.get(), None);
        let normal = cx.debug_bounds("Normal").unwrap();
        let description = cx
            .debug_bounds("Save events and timing, without message or file content.")
            .unwrap();
        assert!(description.size.width > gpui::px(180.));
        assert!(description.size.height <= gpui::px(32.));
        assert!(normal.contains(&description.center()));
        let off = cx.debug_bounds("Off").unwrap().center();
        cx.simulate_click(off, Default::default());
        cx.run_until_parked();
        cx.update(|_, cx| assert_eq!(view.read(cx).selected, Mode::Off));
        assert_eq!(confirmed.get(), None);
        let full = cx.debug_bounds("Full").unwrap().center();
        cx.simulate_click(full, Default::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("diagnostics-warning").is_some());
        assert_eq!(confirmed.get(), None);
        let confirm = cx.debug_bounds("diagnostics-continue").unwrap().center();
        cx.simulate_click(confirm, Default::default());
        cx.run_until_parked();
        assert_eq!(confirmed.get(), Some(Mode::Full));
    }
}
