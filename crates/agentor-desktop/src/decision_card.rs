//! The card of a proposal the operator decides: a one-time model or a project
//! setting. The parent owns delivery and replaces the offer via sync; the card
//! only emits the decision, addressed to the offer it was drawn for.
use crate::theme::{MUTED, TEXT};
use agentor_desktop_model::{
    default_model,
    next_model::{Card, Choice, Decision, Offer, Target},
};
use gpui::{prelude::*, *};
use gpui_component::{
    Sizable,
    button::{Button, ButtonVariants},
};

/// An offer the card can show.
pub trait Decidable: PartialEq + 'static {
    /// Names the card and its buttons in the window.
    const NAME: &'static str;
    fn target(&self) -> &Target;
    fn card(&self) -> Option<Card>;
    fn decide(&self, choice: Choice) -> Option<Decision>;
}

impl Decidable for Offer {
    const NAME: &'static str = "next-model";
    fn target(&self) -> &Target {
        &self.target
    }
    fn card(&self) -> Option<Card> {
        self.card()
    }
    fn decide(&self, choice: Choice) -> Option<Decision> {
        self.decide(choice)
    }
}

impl Decidable for default_model::Offer {
    const NAME: &'static str = "default-model";
    fn target(&self) -> &Target {
        &self.target
    }
    fn card(&self) -> Option<Card> {
        self.card()
    }
    fn decide(&self, choice: Choice) -> Option<Decision> {
        self.decide(choice)
    }
}

pub struct DecisionCard<O> {
    offer: Option<O>,
}

impl<O> Default for DecisionCard<O> {
    fn default() -> Self {
        Self { offer: None }
    }
}

impl<O: Decidable> EventEmitter<Decision> for DecisionCard<O> {}

impl<O: Decidable> DecisionCard<O> {
    pub fn sync(&mut self, offer: Option<O>, cx: &mut Context<Self>) {
        if self.offer != offer {
            self.offer = offer;
            cx.notify();
        }
    }

    /// A click belongs to the offer it was drawn for, not to the one that may
    /// have replaced it since.
    fn decide(&self, target: &Target, choice: Choice, cx: &mut Context<Self>) {
        if let Some(decision) = self
            .offer
            .as_ref()
            .filter(|offer| offer.target() == target)
            .and_then(|offer| offer.decide(choice))
        {
            cx.emit(decision);
        }
    }
}

impl<O: Decidable> Render for DecisionCard<O> {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some((offer, card)) = self
            .offer
            .as_ref()
            .and_then(|offer| Some((offer, offer.card()?)))
        else {
            return div();
        };
        let mut choices = div().flex().flex_wrap().justify_end().gap_1();
        for &choice in card.choices {
            let target = offer.target().clone();
            let button = Button::new(choice.label())
                .small()
                .label(choice.label())
                .on_click(cx.listener(move |this, _, _, cx| this.decide(&target, choice, cx)));
            choices = choices.child(
                div()
                    .debug_selector(move || format!("{}-{choice:?}", O::NAME))
                    .child(if matches!(choice, Choice::Use | Choice::Save) {
                        button.primary()
                    } else {
                        button.ghost()
                    }),
            );
        }
        div()
            .debug_selector(|| O::NAME.into())
            .w_full()
            .min_w_0()
            .my_1()
            .px_3()
            .py_2()
            .rounded(px(10.))
            .bg(rgba(if card.open { 0x4daafc14 } else { 0xffffff08 }))
            .text_size(px(13.))
            .line_height(px(18.))
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .min_w_0()
                    .text_color(rgb(TEXT))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(card.title),
            )
            .child(
                div()
                    .min_w_0()
                    .text_size(px(12.))
                    .text_color(rgb(MUTED))
                    .child(card.detail),
            )
            .child(choices)
    }
}

#[cfg(test)]
mod tests {
    use super::{Choice, Decidable, Decision, DecisionCard};
    use agentor_desktop_model::next_model::examples;
    use agentor_protocol::ProposalId;
    use gpui::{AppContext, KeyUpEvent, Keystroke, Modifiers, TestAppContext, px, size};
    use gpui_component::Root;

    #[gpui::test]
    fn decisions_name_the_offer_that_was_drawn(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let (tx, rx) = std::sync::mpsc::channel();
        let mut card = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|_| DecisionCard::default());
            view.update(cx, |view, cx| view.sync(examples().into_iter().next(), cx));
            cx.subscribe(&view, move |_, _, decision: &Decision, _| {
                tx.send(decision.clone()).unwrap();
            })
            .detach();
            card = Some(view.clone());
            Root::new(view, window, cx)
        });
        let card = card.unwrap();
        // Long names stay inside a narrow chat.
        cx.simulate_resize(size(px(360.), px(400.)));
        cx.run_until_parked();
        let bounds = cx.debug_bounds("next-model").unwrap();
        assert!(bounds.right() <= px(360.));
        for (name, choice) in [
            ("next-model-Use", Choice::Use),
            ("next-model-Keep", Choice::Keep),
        ] {
            let button = cx.debug_bounds(name).unwrap();
            assert!(button.right() <= bounds.right());
            cx.simulate_click(button.center(), Modifiers::default());
            let decision = rx.try_recv().unwrap();
            assert_eq!(decision.choice, choice);
            assert_eq!(decision.target, examples()[0].target);
        }

        // The keyboard reaches the refusal first, then the consent.
        cx.update(|window, _| {
            window.blur();
            window.focus_next();
        });
        for (step, choice) in [("enter", Choice::Keep), ("tab enter", Choice::Use)] {
            cx.simulate_keystrokes(step);
            // A button acts when the key is released.
            cx.simulate_event(KeyUpEvent {
                keystroke: Keystroke::parse("enter").unwrap(),
            });
            assert_eq!(rx.try_recv().unwrap().choice, choice);
        }

        // A late click on a replaced offer decides nothing.
        let old = examples()[0].target.clone();
        cx.update(|_, cx| {
            card.update(cx, |view, cx| {
                let mut next = examples().remove(0);
                next.target.proposal = ProposalId("proposal-9".into());
                view.sync(Some(next), cx);
                view.decide(&old, Choice::Use, cx);
            });
        });
        assert!(rx.try_recv().is_err());

        // The accepted choice offers only its withdrawal.
        cx.update(|_, cx| {
            card.update(cx, |view, cx| view.sync(examples().into_iter().nth(1), cx));
        });
        cx.run_until_parked();
        let cancel = cx.debug_bounds("next-model-Cancel").unwrap();
        cx.simulate_click(cancel.center(), Modifiers::default());
        assert_eq!(rx.try_recv().unwrap().choice, Choice::Cancel);
    }

    /// Every state with the longest names fits a narrow chat, and each of its
    /// buttons emits the decision it names.
    fn every_state_fits<O: Decidable>(
        offers: Vec<O>,
        selector: fn(Choice) -> &'static str,
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_component::init);
        for offer in offers {
            let (tx, rx) = std::sync::mpsc::channel();
            let choices = offer.card().unwrap().choices;
            let target = offer.target().clone();
            let (_, cx) = cx.add_window_view(|window, cx| {
                let view = cx.new(|_| DecisionCard::default());
                view.update(cx, |view, cx| view.sync(Some(offer), cx));
                cx.subscribe(&view, move |_, _, decision: &Decision, _| {
                    tx.send(decision.clone()).unwrap();
                })
                .detach();
                Root::new(view, window, cx)
            });
            cx.simulate_resize(size(px(360.), px(400.)));
            cx.run_until_parked();
            let bounds = cx.debug_bounds(O::NAME).unwrap();
            assert!(bounds.right() <= px(360.) && bounds.bottom() <= px(400.));
            for choice in choices {
                let button = cx.debug_bounds(selector(*choice)).unwrap();
                assert!(button.right() <= bounds.right() && button.bottom() <= bounds.bottom());
                cx.simulate_click(button.center(), Modifiers::default());
                let decision = rx.try_recv().unwrap();
                assert_eq!((decision.choice, &decision.target), (*choice, &target));
            }
        }
    }

    #[gpui::test]
    fn every_one_time_model_state_fits(cx: &mut TestAppContext) {
        every_state_fits(
            examples(),
            |choice| match choice {
                Choice::Use => "next-model-Use",
                Choice::Keep => "next-model-Keep",
                Choice::Cancel => "next-model-Cancel",
                Choice::Dismiss => "next-model-Dismiss",
                Choice::Save | Choice::Decline => unreachable!("not a one-time choice"),
            },
            cx,
        );
    }

    #[gpui::test]
    fn every_default_model_state_fits(cx: &mut TestAppContext) {
        every_state_fits(
            agentor_desktop_model::default_model::examples(),
            |choice| match choice {
                Choice::Save => "default-model-Save",
                Choice::Decline => "default-model-Decline",
                Choice::Dismiss => "default-model-Dismiss",
                Choice::Use | Choice::Keep | Choice::Cancel => {
                    unreachable!("not a choice about the setting")
                }
            },
            cx,
        );
    }
}
