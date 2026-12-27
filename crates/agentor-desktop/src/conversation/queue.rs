use super::*;
use agentor_desktop_model::activity::QueueId;
use agentor_desktop_model::activity::QueuedMessage;
use gpui_component::input::{Input, InputState};

#[derive(Clone, Debug)]
pub enum QueueAction {
    Edit(i64, QueueId, String),
    Remove(i64, QueueId),
}
impl EventEmitter<QueueAction> for Conversation {}

pub(super) struct Editor {
    session: i64,
    id: QueueId,
    input: Entity<InputState>,
    original: String,
}

impl Conversation {
    pub(super) fn reconcile_editor(&mut self, session: Option<i64>) {
        if let Some(editor) = &self.editing
            && (session != Some(editor.session)
                || !self
                    .activity
                    .queued
                    .iter()
                    .any(|q| q.id == editor.id && q.text == editor.original))
        {
            self.editing = None;
        }
    }
    pub(super) fn queue_card(
        &self,
        position: usize,
        item: &QueuedMessage,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id = item.id;
        let session = self.vm.session.unwrap_or_default();
        let text = item.text.clone();
        let mut header = row(26.)
            .child(
                div()
                    .text_color(rgb(ACCENT))
                    .child(format!("Queued · {position}")),
            )
            .when(item.images > 0, |s| {
                s.child(
                    div()
                        .text_color(rgb(MUTED))
                        .child(format!("{} image(s)", item.images)),
                )
            })
            .child(div().flex_1());
        let body = if let Some(editor) = self.editing.as_ref().filter(|e| e.id == id) {
            header = header
                .child(action("Cancel").on_click(cx.listener(|this, _, _, cx| {
                    this.editing = None;
                    cx.notify();
                })))
                .child(action("Save").on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(editor) = &this.editing {
                        let value = editor.input.read(cx).value().to_string();
                        if value == editor.original {
                            this.editing = None;
                            cx.notify();
                        } else if !value.trim().is_empty() {
                            cx.emit(QueueAction::Edit(session, id, value));
                        }
                    }
                })));
            div().child(Input::new(&editor.input).w_full())
        } else {
            if self.worker_controls.unwrap_or(true) {
                header = header
                    .when(self.rewind.is_none() && !self.rewind_pending, |header| {
                        header.child(crate::assets::edit_button("Edit").on_click(cx.listener(
                            move |this, _, window, cx| {
                                if this.rewind.is_some() || this.rewind_pending {
                                    return;
                                }
                                let input =
                                    cx.new(|cx| InputState::new(window, cx).auto_grow(2, 8));
                                input.update(cx, |input, cx| {
                                    input.set_value(text.clone(), window, cx);
                                    input.focus(window, cx);
                                });
                                this.editing = Some(Editor {
                                    session,
                                    id,
                                    input,
                                    original: text.clone(),
                                });
                                cx.notify();
                            },
                        )))
                    })
                    .child(control("Remove", IconName::Delete, false).on_click(
                        cx.listener(move |_, _, _, cx| cx.emit(QueueAction::Remove(session, id))),
                    ));
            }
            div()
                .w_full()
                .text_color(rgb(TEXT))
                .child(item.text.clone())
        };
        div().py_1().child(
            div()
                .id(match id {
                    QueueId::Input(n) => ("queued-input", n as usize),
                    QueueId::FollowUp(n) => ("queued-follow-up", n as usize),
                })
                .w_full()
                .px_3()
                .py_2()
                .bg(rgb(RAISED))
                .border_1()
                .border_color(rgb(EDGE))
                .rounded(px(7.))
                .text_size(px(13.))
                .line_height(px(19.))
                .child(header)
                .child(body),
        )
    }
}
fn action(name: &'static str) -> Stateful<Div> {
    div()
        .id(name)
        .cursor_pointer()
        .px_2()
        .rounded(px(4.))
        .text_color(rgb(MUTED))
        .hover(|s| s.bg(rgb(SELECTED)).text_color(rgb(TEXT)))
        .child(name)
}
