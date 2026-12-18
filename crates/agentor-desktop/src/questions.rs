//! Pending question. The parent owns delivery and removes resolved questions via sync.
use crate::theme::{DIM, PANEL, row};
use agentor_desktop_model::questions::Draft;
use agentor_protocol::{AnswerQuestion, Question};
use gpui::{prelude::*, *};
use gpui_component::{
    Disableable, Selectable,
    button::Button,
    input::{Enter, Input, InputEvent, InputState},
};

pub struct Questions {
    draft: Option<Draft>,
    input: Option<Entity<InputState>>,
}

impl EventEmitter<AnswerQuestion> for Questions {}

impl Questions {
    pub fn new(_window: &mut Window, _cx: &mut Context<Self>) -> Self {
        Self {
            draft: None,
            input: None,
        }
    }

    pub fn sync(&mut self, question: Option<Question>, cx: &mut Context<Self>) {
        if self.draft.as_ref().map(Draft::question) != question.as_ref() {
            self.draft = question.map(Draft::new);
            // Create a fresh editor (including undo history) when a window is available.
            self.input = None;
            cx.notify();
        }
    }

    fn submit(&self, editor: EntityId, skip: bool, cx: &mut Context<Self>) {
        let (Some(draft), Some(input)) = (&self.draft, &self.input) else {
            return;
        };
        if input.entity_id() != editor {
            return;
        }
        if skip {
            cx.emit(draft.skip());
        } else if let Some(answer) = draft.answer(&input.read(cx).value()) {
            cx.emit(answer);
        }
    }
}

impl Render for Questions {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(draft) = &self.draft else {
            return div();
        };
        let input = self.input.get_or_insert_with(|| {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder("Custom answer…"));
            cx.subscribe(&input, |_, _, _: &InputEvent, cx| cx.notify())
                .detach();
            input
        });
        let editor = input.entity_id();
        let text = input.read(cx).value();
        let custom = !text.trim().is_empty();
        let question = draft.question();
        let mut choices = div()
            .id("choices")
            .max_h(px(180.))
            .overflow_y_scroll()
            .child(question.text.clone());
        if !question.options.is_empty() {
            choices = choices.child(div().text_color(rgb(DIM)).child(if custom {
                "Clear the custom answer to choose options"
            } else if question.multiple {
                "Select one or more"
            } else {
                "Select one"
            }));
        }
        for (index, option) in question.options.iter().enumerate() {
            choices = choices.child(
                div().child(
                    Button::new(("choice", index))
                        .label(option.label.clone())
                        .selected(!custom && draft.selected(index))
                        .disabled(custom)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this
                                .input
                                .as_ref()
                                .is_some_and(|input| input.entity_id() == editor)
                                && let Some(draft) = &mut this.draft
                            {
                                draft.toggle(index);
                                cx.notify();
                            }
                        })),
                ),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .bg(rgb(PANEL))
            .child(choices)
            .child(
                div()
                    .id("custom-answer")
                    .capture_action(cx.listener(move |this, _: &Enter, _, cx| {
                        cx.stop_propagation();
                        this.submit(editor, false, cx);
                    }))
                    .child(Input::new(input).w_full()),
            )
            .child(
                row(34.)
                    .child(
                        Button::new("skip").label("Skip").on_click(
                            cx.listener(move |this, _, _, cx| this.submit(editor, true, cx)),
                        ),
                    )
                    .child(
                        Button::new("answer")
                            .label("Answer")
                            .disabled(draft.answer(&text).is_none())
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.submit(editor, false, cx)),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{AnswerQuestion, Questions};
    use agentor_desktop_model::questions::example;
    use agentor_protocol::QuestionAnswer;
    use gpui::{AppContext, TestAppContext};
    use gpui_component::Root;

    #[gpui::test]
    fn enter_sends_custom_text_only_for_current_question(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let (tx, rx) = std::sync::mpsc::channel();
        let mut panel = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Questions::new(window, cx));
            view.update(cx, |view, cx| view.sync(Some(example()), cx));
            cx.subscribe(&view, move |_, _, reply: &AnswerQuestion, _| {
                tx.send(reply.clone()).unwrap()
            })
            .detach();
            panel = Some(view.clone());
            Root::new(view, window, cx)
        });
        let panel = panel.unwrap();
        cx.run_until_parked();
        cx.update(|window, cx| {
            let input = panel.read(cx).input.clone().unwrap();
            input.update(cx, |input, cx| input.focus(window, cx));
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("enter a");
        assert!(rx.try_recv().is_err());
        cx.update(|_, cx| panel.update(cx, |view, cx| view.sync(Some(example()), cx)));
        cx.simulate_keystrokes("enter");
        assert_eq!(
            rx.try_recv().unwrap(),
            AnswerQuestion {
                question_id: example().id,
                answer: QuestionAnswer::Text("a".into())
            }
        );
        cx.update(|_, cx| {
            panel.update(cx, |view, cx| {
                let old = view.input.as_ref().unwrap().entity_id();
                view.sync(None, cx);
                view.submit(old, true, cx);
            })
        });
        assert!(rx.try_recv().is_err());
    }
}
