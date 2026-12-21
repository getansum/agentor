//! Compact agent list; selecting a worker opens its chat in the workspace.
use crate::{theme::*, ui::control};
use agentor_desktop_model::agents::{Event, Props};
use agentor_protocol::SessionPhase;
use gpui::{prelude::*, *};
use gpui_component::IconName;

#[derive(Default)]
pub struct Agents {
    props: Props,
}
impl EventEmitter<Event> for Agents {}

pub fn render_heading() -> Div {
    row(HEADER).px(px(10.)).child(heading().child("Agents"))
}

impl Agents {
    pub fn sync(&mut self, props: Props, cx: &mut Context<Self>) {
        if self.props != props {
            self.props = props;
            cx.notify();
        }
    }

    pub fn row_count(&self) -> usize {
        if self.props.error.is_some() {
            1
        } else {
            self.props.agents.len().max(1)
        }
    }

    pub fn render_row(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let body = row(SESSION).w_full().px(px(10.));
        if let Some(error) = &self.props.error {
            return body
                .text_color(rgb(AMBER))
                .child(error.clone())
                .into_any_element();
        }
        let Some(agent) = self.props.agents.get(index) else {
            return body
                .text_color(rgb(DIM))
                .child("No open background agents.")
                .into_any_element();
        };
        let id = agent.id.clone();
        let key_id = id.clone();
        let stop = agent.stop();
        body.id(SharedString::from(agent.id.clone()))
            .child(
                div()
                    .id("agent-chat")
                    .debug_selector(|| format!("agent-{}", agent.id))
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .cursor_pointer()
                    .focusable()
                    .tab_index(0)
                    .hover(|s| s.text_color(rgb(ACCENT)))
                    .child(agent.id.clone())
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(Event::Inspect(id.clone()))))
                    .on_key_down(cx.listener(move |_, key: &KeyDownEvent, _, cx| {
                        if key.keystroke.key == "enter" {
                            cx.emit(Event::Inspect(key_id.clone()));
                        }
                    })),
            )
            .child(crate::assets::chat_button().on_click(cx.listener({
                let id = agent.id.clone();
                move |_, _, _, cx| cx.emit(Event::Inspect(id.clone()))
            })))
            .when(agent.phase == SessionPhase::Running, |s| {
                s.child(crate::spinner::running(ACCENT))
            })
            .child(div().text_color(rgb(DIM)).child(agent.status()))
            .when(matches!(stop, Event::Cancel(_)), |s| {
                s.child(
                    control("Cancel agent turn", IconName::Close, false)
                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(stop.clone()))),
                )
            })
            .into_any_element()
    }
}
