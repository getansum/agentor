//! Pending question. The parent owns delivery and removes resolved questions via sync.
use crate::theme::{ACCENT, DIM, MUTED, TEXT};
use agentor_desktop_model::questions::Draft;
use agentor_protocol::{AnswerQuestion, Question};
use gpui::{prelude::*, *};
use gpui_component::{
    Disableable, Sizable,
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    input::{Enter, Input, InputEvent, InputState},
    radio::Radio,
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

fn choice_style<T: Styled + InteractiveElement + IntoElement>(
    control: T,
    selected: bool,
    disabled: bool,
) -> T {
    control
        .w_full()
        .min_w_0()
        .items_start()
        .gap(px(8.))
        .px(px(8.))
        .py(px(4.))
        .rounded(px(6.))
        .text_size(px(13.))
        .line_height(px(18.))
        .text_color(rgb(if disabled {
            DIM
        } else if selected {
            ACCENT
        } else {
            TEXT
        }))
        .when(selected, |s| s.bg(rgba(0x4daafc20)))
        .when(!disabled && !selected, |s| {
            s.hover(|s| s.bg(rgba(0xffffff0d)))
        })
}

impl Render for Questions {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(draft) = &self.draft else {
            return div();
        };
        let question = draft.question();
        let input = self.input.get_or_insert_with(|| {
            let placeholder = if question.options.is_empty() {
                "Type your answer…"
            } else {
                "Or type your own answer…"
            };
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
            cx.subscribe(&input, |_, _, _: &InputEvent, cx| cx.notify())
                .detach();
            input
        });
        let editor = input.entity_id();
        let text = input.read(cx).value();
        let custom = !text.trim().is_empty();
        let mut prompt = div()
            .id(("choices", editor))
            .w_full()
            .min_w_0()
            .max_h(px(
                (f32::from(window.viewport_size().height) * 0.4).clamp(100., 280.)
            ))
            .overflow_y_scroll()
            .child(
                div()
                    .min_w_0()
                    .text_size(px(14.))
                    .line_height(px(20.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(question.text.clone()),
            );
        if !question.options.is_empty() {
            let hint = if custom {
                "Clear your answer to use the options"
            } else if question.multiple {
                "Select one or more"
            } else {
                "Select one"
            };
            let mut choices = div().w_full().min_w_0().flex().flex_col().gap_1().mt_2();
            for (index, option) in question.options.iter().enumerate() {
                let selected = !custom && draft.selected(index);
                let toggle = cx.listener(move |this, _: &bool, _, cx| {
                    if this
                        .input
                        .as_ref()
                        .is_some_and(|input| input.entity_id() == editor)
                        && let Some(draft) = &mut this.draft
                    {
                        draft.toggle(index);
                        cx.notify();
                    }
                });
                let label = div()
                    .debug_selector(|| format!("question-option-{index}"))
                    .min_w_0()
                    .line_height(px(18.))
                    .child(option.label.clone());
                let id = ("choice", index);
                choices = if question.multiple {
                    let control = Checkbox::new(id)
                        .checked(selected)
                        .disabled(custom)
                        .child(label)
                        .on_click(toggle);
                    choices.child(choice_style(control, selected, custom))
                } else {
                    let control = Radio::new(id)
                        .checked(selected)
                        .disabled(custom)
                        .child(label)
                        .on_click(toggle);
                    choices.child(choice_style(control, selected, custom))
                };
            }
            prompt = prompt
                .child(
                    div()
                        .mt(px(4.))
                        .text_size(px(12.))
                        .text_color(rgb(MUTED))
                        .child(hint),
                )
                .child(choices);
        }
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_2()
            .px_3()
            .py_2()
            .rounded(px(10.))
            .bg(rgba(0x4daafc0c))
            .text_color(rgb(TEXT))
            .child(prompt)
            .child(
                div()
                    .debug_selector(|| "question-answer-footer".into())
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .id("custom-answer")
                            .capture_action(cx.listener(move |this, _: &Enter, _, cx| {
                                cx.stop_propagation();
                                this.submit(editor, false, cx);
                            }))
                            .child(Input::new(input).small().bordered(false).w_full()),
                    )
                    .child(
                        Button::new("skip").small().ghost().label("Skip").on_click(
                            cx.listener(move |this, _, _, cx| this.submit(editor, true, cx)),
                        ),
                    )
                    .child(
                        Button::new("answer")
                            .small()
                            .primary()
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
