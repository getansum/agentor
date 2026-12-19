//! Agent controls emit commands; the project worker owns all runtime state.
use crate::theme::*;
use agentor_desktop_model::agents::{Event, Props};
use gpui::{prelude::*, *};
use gpui_component::input::{Input, InputState};

#[derive(Default)]
pub struct Agents {
    props: Props,
    editor: Option<(String, Entity<InputState>)>,
}

impl EventEmitter<Event> for Agents {}

impl Agents {
    pub fn sync(&mut self, props: Props, cx: &mut Context<Self>) {
        if self.props == props {
            return;
        }
        if let Some((id, _)) = &self.editor
            && !props.agents.iter().any(|a| a.id == *id && a.can_start())
        {
            self.editor = None;
        }
        self.props = props;
        cx.notify();
    }

    fn edit(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Prompt for agent"));
        input.update(cx, |input, cx| input.focus(window, cx));
        self.editor = Some((id, input));
        cx.notify();
    }

    fn submit(&self, cx: &mut Context<Self>) {
        if let Some((id, input)) = &self.editor
            && let Some(agent) = self.props.agents.iter().find(|a| a.id == *id)
            && let Some(event) = agent.start(&input.read(cx).value())
        {
            cx.emit(event);
        }
    }
}

fn button(label: &'static str) -> Stateful<Div> {
    div()
        .id(label)
        .cursor_pointer()
        .rounded(px(4.))
        .px(px(6.))
        .text_color(rgb(ACCENT))
        .hover(|s| s.bg(rgb(RAISED)))
        .child(label)
}

impl Render for Agents {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut list = div()
            .id("agents")
            .w_full()
            .px(px(10.))
            .child(row(HEADER).child(heading().child("Agents")));
        if let Some(error) = &self.props.error {
            return list.child(div().text_color(rgb(AMBER)).child(error.clone()));
        }
        if self.props.agents.is_empty() {
            return list.child(
                div()
                    .text_color(rgb(DIM))
                    .child("No open background agents."),
            );
        }
        for agent in &self.props.agents {
            let id = agent.id.clone();
            let stop = agent.stop();
            let label = if matches!(stop, Event::Cancel(_)) {
                "Cancel turn"
            } else {
                "Close"
            };
            let mut actions = row(HEADER)
                .child(
                    button("Inspect").on_click(
                        cx.listener(move |_, _, _, cx| cx.emit(Event::Inspect(id.clone()))),
                    ),
                )
                .child(
                    button(label).on_click(cx.listener(move |_, _, _, cx| cx.emit(stop.clone()))),
                );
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
            if let Some((_, input)) = self.editor.as_ref().filter(|(id, _)| id == &agent.id) {
                card = card.child(Input::new(input));
                actions = actions
                    .child(button("Send").on_click(cx.listener(|this, _, _, cx| this.submit(cx))))
                    .child(button("Dismiss").on_click(cx.listener(|this, _, _, cx| {
                        this.editor = None;
                        cx.notify();
                    })));
            } else if agent.can_start() {
                let id = agent.id.clone();
                actions = actions.child(button("Start turn").on_click(
                    cx.listener(move |this, _, window, cx| this.edit(id.clone(), window, cx)),
                ));
            }
            list = list.child(card.child(actions));
        }
        list
    }
}

#[cfg(test)]
mod tests {
    use super::{Agents, Props};
    use agentor_desktop_model::agents::example;
    use gpui::{AppContext, TestAppContext};

    #[gpui::test]
    fn sync_drops_the_editor_when_its_agent_disappears(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        cx.add_window_view(|window, cx| {
            let panel = cx.new(|_| Agents::default());
            panel.update(cx, |view, cx| {
                view.sync(example(), cx);
                view.edit("review".into(), window, cx);
                view.sync(example(), cx);
                assert!(view.editor.is_some());
                view.sync(Props::default(), cx);
                assert!(view.editor.is_none());
            });
            gpui_component::Root::new(panel, window, cx)
        });
    }
}
