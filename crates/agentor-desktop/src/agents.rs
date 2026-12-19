//! Agent controls emit commands; the project worker owns all runtime state.
use crate::theme::*;
use agentor_desktop_model::agents::{Event, Props};
use gpui::{prelude::*, *};
use gpui_component::input::{Input, InputState};

#[derive(Default)]
pub struct Agents {
    props: Props,
    editor: Option<(usize, Entity<InputState>)>,
}

impl EventEmitter<Event> for Agents {}

impl Agents {
    pub fn sync(&mut self, props: Props, cx: &mut Context<Self>) {
        if self.props == props {
            return;
        }
        self.editor = self.editor.take().and_then(|(index, input)| {
            let id = &self.props.agents[index].id;
            let index = props
                .agents
                .iter()
                .position(|a| &a.id == id && a.can_start())?;
            Some((index, input))
        });
        self.props = props;
        cx.notify();
    }

    fn edit(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self
            .props
            .agents
            .iter()
            .position(|a| a.id == id && a.can_start())
        else {
            return;
        };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Prompt for agent"));
        input.update(cx, |input, cx| input.focus(window, cx));
        self.editor = Some((index, input));
        cx.notify();
    }

    fn submit(&self, cx: &mut Context<Self>) {
        if let Some((index, input)) = &self.editor
            && let Some(event) = self.props.agents[*index].start(&input.read(cx).value())
        {
            cx.emit(event);
        }
    }

    pub fn row_count(&self) -> usize {
        if self.props.error.is_some() {
            1
        } else {
            self.props.agents.len().max(1)
        }
    }

    pub fn editor_focus(&self, cx: &App) -> Option<(usize, FocusHandle)> {
        if self.props.error.is_some() {
            return None;
        }
        self.editor
            .as_ref()
            .map(|(index, input)| (*index, input.focus_handle(cx)))
    }
}

fn button(label: &'static str) -> Stateful<Div> {
    div()
        .id(label)
        .debug_selector(|| label.into())
        .cursor_pointer()
        .rounded(px(4.))
        .px(px(6.))
        .text_color(rgb(ACCENT))
        .hover(|s| s.bg(rgb(RAISED)))
        .child(label)
}

pub fn render_heading() -> Div {
    row(HEADER).px(px(10.)).child(heading().child("Agents"))
}

impl Agents {
    pub fn render_row(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let body = div().w_full().px(px(10.));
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
        let stop = agent.stop();
        let label = if matches!(stop, Event::Cancel(_)) {
            "Cancel turn"
        } else {
            "Close"
        };
        let mut actions = row(HEADER)
            .child(
                button("Inspect")
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(Event::Inspect(id.clone())))),
            )
            .child(button(label).on_click(cx.listener(move |_, _, _, cx| cx.emit(stop.clone()))));
        let mut card = div()
            .id(SharedString::from(agent.id.clone()))
            .border_t_1()
            .border_color(rgb(EDGE))
            .child(
                row(HEADER)
                    .child(heading().flex_1().truncate().child(agent.id.clone()))
                    .when(
                        agent.phase == agentor_protocol::SessionPhase::Running,
                        |s| s.child(crate::spinner::running(ACCENT)),
                    )
                    .child(agent.status()),
            )
            .child(div().text_color(rgb(DIM)).child(agent.profile.clone()));
        if let Some(text) = &agent.inspection {
            card = card.child(div().text_color(rgb(MUTED)).child(text.clone()));
        }
        if let Some((_, input)) = self.editor.as_ref().filter(|(slot, _)| *slot == index) {
            card = card.child(Input::new(input));
            actions = actions
                .child(button("Send").on_click(cx.listener(|this, _, _, cx| this.submit(cx))))
                .child(button("Dismiss").on_click(cx.listener(|this, _, _, cx| {
                    this.editor = None;
                    cx.notify();
                })));
        } else if agent.can_start() {
            let id = agent.id.clone();
            actions = actions.child(
                button("Start turn")
                    .on_click(cx.listener(move |this, _, window, cx| this.edit(&id, window, cx))),
            );
        }
        body.child(card.child(actions)).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{Agents, Props};
    use agentor_desktop_model::agents::example;
    use gpui::{AppContext, Context, Render, TestAppContext, Window, div, prelude::IntoElement};

    struct Blank;
    impl Render for Blank {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    #[gpui::test]
    fn sync_drops_the_editor_when_its_agent_disappears(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        cx.add_window_view(|window, cx| {
            let panel = cx.new(|_| Agents::default());
            panel.update(cx, |view, cx| {
                view.sync(example(), cx);
                view.edit("review", window, cx);
                view.sync(example(), cx);
                assert!(view.editor.is_some());
                view.sync(Props::default(), cx);
                assert!(view.editor.is_none());
            });
            gpui_component::Root::new(cx.new(|_| Blank), window, cx)
        });
    }
}
