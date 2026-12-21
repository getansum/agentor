use crate::theme::{AMBER, MUTED, TEXT};
use agentor_desktop_model::permissions::{
    Event, Queue, display_arg, form_schema, prompt, valid_answer,
};
use agentor_protocol::{
    PermissionOperation, PermissionRequest, PermissionRequestId, PermissionResponse,
};
use gpui::{prelude::*, *};
use gpui_component::{
    Sizable,
    button::{Button, ButtonVariants},
    input::{Input, InputState},
};

#[derive(Default)]
pub struct Permissions {
    queue: Queue,
    input: Option<Entity<InputState>>,
    invalid: bool,
}

impl EventEmitter<Event> for Permissions {}

impl Permissions {
    pub fn new(_: &mut Window, _: &mut Context<Self>) -> Self {
        Self::default()
    }

    pub fn sync(&mut self, requests: Vec<PermissionRequest>, cx: &mut Context<Self>) {
        let previous = self.queue.current().map(|r| r.0);
        self.queue.sync(requests);
        if previous != self.queue.current().map(|r| r.0) {
            self.input = None;
            self.invalid = false;
        }
        cx.notify();
    }

    fn decide(&mut self, id: PermissionRequestId, allow: bool, cx: &mut Context<Self>) {
        let Some((current, op, _)) = self.queue.current() else {
            return;
        };
        if current != id {
            return;
        }
        let response = if !allow {
            PermissionResponse::Deny
        } else if let Some(schema) = form_schema(op) {
            let Some(input) = &self.input else { return };
            let text = input.read(cx).value();
            if !valid_answer(&schema, &text) {
                self.invalid = true;
                cx.notify();
                return;
            }
            PermissionResponse::Input(text.to_string())
        } else {
            PermissionResponse::Approve
        };
        self.answer(id, response, cx);
    }

    fn answer(
        &mut self,
        id: PermissionRequestId,
        response: PermissionResponse,
        cx: &mut Context<Self>,
    ) {
        if let Some(event) = self.queue.decide(id, response) {
            self.input = None;
            self.invalid = false;
            cx.emit(event);
            cx.notify();
        }
    }
}

impl Render for Permissions {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some((id, op, count)) = self.queue.current() else {
            return div();
        };
        let form = form_schema(op).is_some();
        let prompt = prompt(op);
        let mut card = div()
            .my_1()
            .px_3()
            .py_2()
            .rounded(px(10.))
            .bg(rgba(0xe2c08d0e))
            .text_size(px(13.))
            .line_height(px(18.))
            .flex()
            .flex_col()
            .gap_2()
            .text_color(rgb(TEXT))
            .child(
                div()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(AMBER))
                                    .child(prompt.title),
                            )
                            .when(count > 1, |row| {
                                row.child(
                                    div()
                                        .text_color(rgb(MUTED))
                                        .child(format!("{count} pending")),
                                )
                            }),
                    )
                    .child(div().text_color(rgb(MUTED)).child(prompt.context)),
            )
            .child(
                div()
                    .id(("operation", id.0 as usize))
                    .px_2()
                    .py_1()
                    .rounded(px(5.))
                    .bg(rgba(0x00000029))
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .max_h(px(128.))
                    .overflow_scroll()
                    .font_family("Lilex")
                    .child(prompt.target),
            );
        if form {
            let input = self.input.get_or_insert_with(|| {
                cx.new(|cx| InputState::new(window, cx).placeholder("Answer as a JSON object"))
            });
            card = card.child(Input::new(input).small().bordered(false).w_full());
            if self.invalid {
                card =
                    card.child(div().text_color(rgb(AMBER)).child(
                        "Enter a JSON object with all required fields and no unknown fields.",
                    ));
            }
        }
        card = card.child(
            div()
                .flex()
                .flex_wrap()
                .justify_end()
                .gap_1()
                .child(
                    Button::new(("deny", id.0 as usize))
                        .ghost()
                        .small()
                        .label("Deny once")
                        .on_click(cx.listener(move |this, _, _, cx| this.decide(id, false, cx))),
                )
                .child(
                    Button::new(("allow", id.0 as usize))
                        .small()
                        .warning()
                        .label(prompt.action)
                        .on_click(cx.listener(move |this, _, _, cx| this.decide(id, true, cx))),
                ),
        );
        if let PermissionOperation::ExternalPaths { scopes, access, .. } = op
            && !scopes.is_empty()
        {
            let mut list = div()
                .id(("scopes", id.0 as usize))
                .max_h(px(160.))
                .overflow_y_scroll();
            for (index, scope) in scopes.iter().enumerate() {
                let kind = if scope.recursive {
                    "Folder and all contents"
                } else {
                    "This path only"
                };
                let row = div().mt_1().child(
                    div()
                        .font_family("Lilex")
                        .child(format!("{kind}: {}", display_arg(scope.path.as_os_str()))),
                );
                let mut actions = div().mt_1().flex().flex_wrap().gap_1();
                for (allow, label) in [(false, "Always deny"), (true, "Always allow")] {
                    let scope = scope.clone();
                    actions = actions.child(
                        Button::new((label, index))
                            .xsmall()
                            .ghost()
                            .label(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.answer(
                                    id,
                                    PermissionResponse::Remember {
                                        scope: scope.clone(),
                                        allow,
                                    },
                                    cx,
                                )
                            })),
                    );
                }
                list = list.child(row.child(actions));
            }
            card = card.child(
                div()
                    .pt_1()
                    .text_size(px(12.))
                    .text_color(rgb(MUTED))
                    .child(format!("Remember {access} access for this project"))
                    .child(list),
            );
        }
        card
    }
}

#[cfg(test)]
mod tests {
    use super::{Event, PermissionRequestId, PermissionResponse, Permissions};
    use agentor_desktop_model::permissions::example;
    use gpui::{AppContext, TestAppContext};
    use gpui_component::Root;

    #[gpui::test]
    fn only_explicit_valid_answers_emit(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let (tx, rx) = std::sync::mpsc::channel();
        let mut panel = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Permissions::new(window, cx));
            cx.subscribe(&view, move |_, _, event: &Event, _| {
                assert!(tx.send(event.clone()).is_ok())
            })
            .detach();
            view.update(cx, |view, cx| view.sync(example(), cx));
            panel = Some(view.clone());
            Root::new(view, window, cx)
        });
        let Some(panel) = panel else {
            panic!("missing panel")
        };
        cx.run_until_parked();
        assert!(rx.try_recv().is_err());
        cx.update(|_, cx| {
            panel.update(cx, |view, cx| view.decide(PermissionRequestId(1), true, cx))
        });
        assert_eq!(
            rx.try_recv().map(|e| e.response),
            Ok(PermissionResponse::Approve)
        );
        cx.run_until_parked();
        let id = PermissionRequestId(2);
        let answer = r#"{"project":"desktop"}"#;
        cx.update(|window, cx| {
            panel.update(cx, |view, cx| {
                view.decide(id, true, cx);
                assert!(view.invalid);
                let Some(input) = &view.input else {
                    panic!("missing form")
                };
                input.update(cx, |input, cx| input.set_value(answer, window, cx));
                view.decide(id, true, cx);
            })
        });
        assert_eq!(
            rx.try_recv(),
            Ok(Event {
                id,
                response: PermissionResponse::Input(answer.into())
            })
        );
        assert!(rx.try_recv().is_err());
    }
}
