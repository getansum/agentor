use crate::theme::{AMBER, PANEL, TEXT};
use agentor_desktop_model::permissions::{Event, Queue, details};
use agentor_protocol::{
    PermissionOperation, PermissionRequest, PermissionRequestId, PermissionResponse,
};
use gpui::{prelude::*, *};
use gpui_component::{
    Sizable,
    button::{Button, ButtonVariants},
    input::{Input, InputState},
};
use serde_json::Value;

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

// URL elicitations need consent only; form elicitations require a JSON object.
fn form_schema(op: &PermissionOperation) -> Option<Value> {
    let PermissionOperation::McpInput { request, .. } = op else {
        return None;
    };
    let data = serde_json::from_str::<Value>(request).unwrap_or_default();
    (data["mode"] != "url").then(|| data["requestedSchema"].clone())
}

fn valid_answer(schema: &Value, text: &str) -> bool {
    let Ok(Value::Object(fields)) = serde_json::from_str(text) else {
        return false;
    };
    fields
        .keys()
        .all(|key| schema["properties"].get(key).is_some())
        && schema["required"].as_array().is_none_or(|keys| {
            keys.iter()
                .all(|key| key.as_str().is_some_and(|k| fields.contains_key(k)))
        })
}

impl Render for Permissions {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some((id, op, count)) = self.queue.current() else {
            return div();
        };
        let form = form_schema(op).is_some();
        let title = match op {
            PermissionOperation::LocalCommand { .. } => "Run this command?",
            PermissionOperation::ExternalPaths { .. } => "Allow access outside the workspace?",
            PermissionOperation::DeleteFile { .. } => "Delete this file?",
            PermissionOperation::McpInput { .. } => "Respond to this server?",
            PermissionOperation::McpSampling { .. } => "Generate a response?",
            PermissionOperation::McpTool { .. } => "Run this MCP tool?",
        };
        let mut card = crate::theme::card(AMBER)
            .m_2()
            .child(crate::theme::heading().child(title))
            .text_color(rgb(TEXT))
            .child(
                div()
                    .my_1()
                    .text_color(rgb(AMBER))
                    .child(format!("Permission #{} · {count} pending", id.0)),
            )
            .child(
                div()
                    .id(("operation", id.0 as usize))
                    .p_2()
                    .rounded(px(4.))
                    .bg(rgb(PANEL))
                    .line_height(px(18.))
                    .max_h(px(128.))
                    .overflow_scroll()
                    .font_family("Lilex")
                    .child(details(op)),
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
                    "Folder + subfolders"
                } else {
                    "File"
                };
                let mut row = div().mt_1().child(
                    div()
                        .font_family("Lilex")
                        .child(format!("{kind}: {:?}", scope.path)),
                );
                let mut actions = div().flex().gap_1();
                for (allow, label) in [(false, "Always deny"), (true, "Always allow")] {
                    let scope = scope.clone();
                    actions =
                        actions.child(Button::new((label, index)).xsmall().label(label).on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.answer(
                                    id,
                                    PermissionResponse::Remember {
                                        scope: scope.clone(),
                                        allow,
                                    },
                                    cx,
                                )
                            }),
                        ));
                }
                row = row.child(actions);
                list = list.child(row);
            }
            card = card
                .child(
                    div()
                        .mt_2()
                        .child(format!("Remember {access} access for this project")),
                )
                .child(list);
        }
        if form {
            let input = self.input.get_or_insert_with(|| {
                cx.new(|cx| InputState::new(window, cx).placeholder("Response as a JSON object"))
            });
            card = card.child(Input::new(input).w_full());
            if self.invalid {
                card =
                    card.child(div().text_color(rgb(AMBER)).child(
                        "Enter a JSON object with all required fields and no unknown fields.",
                    ));
            }
        }
        card.child(
            div()
                .mt_2()
                .flex()
                .flex_wrap()
                .gap_1()
                .child(
                    Button::new(("deny", id.0 as usize))
                        .xsmall()
                        .label("Deny once")
                        .on_click(cx.listener(move |this, _, _, cx| this.decide(id, false, cx))),
                )
                .child(
                    Button::new(("allow", id.0 as usize))
                        .xsmall()
                        .warning()
                        .label(if form { "Send once" } else { "Allow once" })
                        .on_click(cx.listener(move |this, _, _, cx| this.decide(id, true, cx))),
                ),
        )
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
