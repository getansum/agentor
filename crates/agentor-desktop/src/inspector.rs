//! Single activity overview and independent decision cards for the chat column.
use crate::{
    agents::{Agents, render_heading as agents_heading},
    context,
    permission::Permissions,
    questions::Questions,
    tasks,
    theme::*,
};
use agentor_desktop_model::{agents, context as budget, permissions, questions, tasks as jobs};
use agentor_protocol::{
    AnswerQuestion, PermissionRequest, Question, SessionPhase, SessionSnapshot,
};
use gpui::{prelude::*, *};

#[derive(Clone)]
pub enum Event {
    Resolve(permissions::Event),
    Answer(AnswerQuestion),
    Agent(agents::Event),
}
#[derive(Default)]
pub struct Props {
    requests: Vec<PermissionRequest>,
    question: Option<Question>,
    agents: agents::Props,
    tasks: jobs::Props,
    context: budget::Props,
}
impl Props {
    pub fn from_snapshot(
        snapshot: Option<&SessionSnapshot>,
        requests: Vec<PermissionRequest>,
        agents: agents::Props,
        context: budget::Props,
    ) -> Self {
        let question = snapshot.and_then(|s| match &s.phase {
            SessionPhase::WaitingForAnswer(q) => Some(q.clone()),
            _ => None,
        });
        Self {
            requests,
            question,
            agents,
            tasks: snapshot.map(jobs::Props::from).unwrap_or_default(),
            context,
        }
    }
}
pub struct Inspector {
    props: Props,
    pending: bool,
    permissions: Entity<Permissions>,
    questions: Entity<Questions>,
    agents: Entity<Agents>,
    work: ListState,
    agent_rows: usize,
    editor_focus: Option<(usize, FocusHandle)>,
    #[cfg(test)]
    built_rows: Vec<usize>,
}
impl EventEmitter<Event> for Inspector {}
impl Inspector {
    pub fn new(w: &mut Window, cx: &mut Context<Self>) -> Self {
        let permissions = cx.new(|cx| Permissions::new(w, cx));
        let questions = cx.new(|cx| Questions::new(w, cx));
        let agents = cx.new(|_| Agents::default());
        cx.subscribe(&permissions, |_, _, e: &permissions::Event, cx| {
            cx.emit(Event::Resolve(e.clone()))
        })
        .detach();
        cx.subscribe(&questions, |_, _, e: &AnswerQuestion, cx| {
            cx.emit(Event::Answer(e.clone()))
        })
        .detach();
        cx.subscribe(&agents, |_, _, e: &agents::Event, cx| {
            cx.emit(Event::Agent(e.clone()))
        })
        .detach();
        cx.observe(&agents, |this, _, cx| {
            this.sync_editor_focus(cx);
            cx.notify();
        })
        .detach();
        Self {
            props: Props::default(),
            pending: false,
            permissions,
            questions,
            agents,
            // Agents heading, empty agents, Tasks heading, empty tasks.
            work: ListState::new(4, ListAlignment::Top, px(120.)),
            agent_rows: 1,
            editor_focus: None,
            #[cfg(test)]
            built_rows: Vec::new(),
        }
    }
    pub fn example(w: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut panel = Self::new(w, cx);
        panel.sync(
            Props {
                requests: permissions::example(),
                question: Some(questions::example()),
                agents: agents::example(),
                tasks: jobs::example(),
                context: budget::example(),
            },
            cx,
        );
        panel
    }
    pub fn set_pending(&mut self, pending: bool, cx: &mut Context<Self>) {
        self.pending = pending;
        cx.notify();
    }
    pub fn sync(&mut self, mut props: Props, cx: &mut Context<Self>) {
        self.permissions
            .update(cx, |view, cx| view.sync(props.requests.clone(), cx));
        self.questions
            .update(cx, |view, cx| view.sync(props.question.clone(), cx));
        self.agents.update(cx, |view, cx| {
            view.sync(std::mem::take(&mut props.agents), cx);
        });
        let agent_rows = self.agents.read(cx).row_count();
        if self.agent_rows != agent_rows {
            // Remove the old focus registration before changing the list indices.
            self.update_editor_focus(None);
            let shared = self.agent_rows.min(agent_rows);
            self.work
                .splice(1 + shared..1 + self.agent_rows, agent_rows - shared);
            self.agent_rows = agent_rows;
        }
        let old_tasks = self.props.tasks.tasks.len().max(1);
        let new_tasks = props.tasks.tasks.len().max(1);
        if old_tasks != new_tasks {
            let start = self.agent_rows + 2;
            let shared = old_tasks.min(new_tasks);
            self.work
                .splice(start + shared..start + old_tasks, new_tasks - shared);
        }
        self.props = props;
        self.sync_editor_focus(cx);
        cx.notify();
    }

    fn sync_editor_focus(&mut self, cx: &App) {
        self.update_editor_focus(self.agents.read(cx).editor_focus(cx));
    }

    fn update_editor_focus(&mut self, focus: Option<(usize, FocusHandle)>) {
        if self.editor_focus == focus {
            return;
        }
        // GPUI keeps the focused input mounted when its card scrolls offscreen.
        let top = self.work.logical_scroll_top();
        if let Some((index, _)) = self.editor_focus.take() {
            self.work.splice(index + 1..index + 2, 1);
        }
        if let Some((index, handle)) = &focus {
            self.work
                .splice_focusable(index + 1..index + 2, [Some(handle.clone())]);
        }
        self.editor_focus = focus;
        self.work.scroll_to(top);
    }

    fn work_row(&mut self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        #[cfg(test)]
        self.built_rows.push(index);
        match index {
            0 => agents_heading().into_any_element(),
            i if i <= self.agent_rows => self
                .agents
                .update(cx, |agents, cx| agents.render_row(i - 1, cx)),
            i if i == self.agent_rows + 1 => tasks::render_heading().into_any_element(),
            i => {
                let task = i - self.agent_rows - 2;
                tasks::render_row(self.props.tasks.tasks.get(task), task).into_any_element()
            }
        }
    }

    pub fn decisions(&self) -> Option<Stateful<Div>> {
        let permission = !self.props.requests.is_empty();
        let question = self.props.question.is_some();
        (!self.pending && (permission || question)).then(|| {
            div()
                .id("chat-decisions")
                .mx(px(16.))
                .my_1()
                .max_h(px(210.))
                .overflow_y_scroll()
                .bg(rgb(PANEL))
                .when(permission, |s| s.child(self.permissions.clone()))
                .when(question, |s| s.child(self.questions.clone()))
        })
    }
}
impl Render for Inspector {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let render_row = cx.processor(|this, index, _, cx| this.work_row(index, cx));
        div()
            .id("activity-overview")
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("activity-context")
                    .max_h(relative(0.55))
                    .flex_shrink_0()
                    .overflow_y_scroll()
                    .p_2()
                    .child(heading().child("Context"))
                    .child(context::render(&self.props.context)),
            )
            .child(
                div()
                    .id("activity-work")
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .border_t_1()
                    .border_color(rgb(EDGE))
                    .child(
                        list(self.work.clone(), render_row)
                            .flex_1()
                            .min_h_0()
                            .w_full(),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{Event, Inspector, Props, agents, jobs};
    use gpui::{
        AppContext, Context, Entity, ListOffset, Modifiers, MouseButton, Render, TestAppContext,
        Window, div,
        prelude::{IntoElement, ParentElement, Styled},
        px, size,
    };
    use std::{cell::RefCell, rc::Rc};

    struct ActivityPanel(Entity<Inspector>);
    impl Render for ActivityPanel {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().flex().flex_col().child(self.0.clone())
        }
    }

    #[gpui::test]
    fn work_lists_build_only_a_window_and_keep_the_agent_editor(cx: &mut TestAppContext) {
        const AGENTS: usize = 5_000;
        const TASKS: usize = 10_000;
        cx.update(gpui_component::init);
        let events = Rc::new(RefCell::new(Vec::new()));
        let mut inspector = None;
        let (_, window) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| {
                let mut view = Inspector::new(window, cx);
                let mut props = Props::default();
                let fixture = agents::example().agents;
                props.agents.agents = (1..AGENTS)
                    .map(|i| agents::Agent {
                        id: format!("agent-{i}"),
                        ..fixture[0].clone()
                    })
                    .chain([fixture[1].clone()])
                    .collect();
                let task = jobs::example().tasks[0];
                props.tasks.tasks = (1..=TASKS)
                    .map(|number| {
                        let mut task = task;
                        task.id.local_number = number as _;
                        task
                    })
                    .collect();
                view.sync(props, cx);
                view
            });
            let log = events.clone();
            cx.subscribe(&view, move |_, _, e: &Event, _| {
                if let Event::Agent(event) = e {
                    log.borrow_mut().push(event.clone());
                }
            })
            .detach();
            inspector = Some(view.clone());
            let panel = cx.new(|_| ActivityPanel(view));
            gpui_component::Root::new(panel, window, cx)
        });
        let view = inspector.unwrap();
        window.simulate_resize(size(px(392.), px(440.)));
        window.run_until_parked();
        view.update(window, |v, cx| {
            assert_eq!(v.work.item_count(), AGENTS + TASKS + 2);
            assert!(
                (1..100).contains(&v.built_rows.len()),
                "initial work window: {}",
                v.built_rows.len()
            );
            assert!(!v.built_rows.contains(&AGENTS));
            v.built_rows.clear();
            v.work.scroll_to(ListOffset {
                item_ix: AGENTS,
                offset_in_item: px(0.),
            });
            cx.notify();
        });
        window.run_until_parked();
        view.update(window, |v, _| {
            assert!(
                (1..100).contains(&v.built_rows.len()),
                "agent tail window: {}",
                v.built_rows.len()
            );
            assert!(v.built_rows.contains(&AGENTS));
        });
        let click = |window: &mut gpui::VisualTestContext, label| {
            let point = window.debug_bounds(label).expect(label).center();
            window.simulate_mouse_down(point, MouseButton::Left, Modifiers::default());
            window.simulate_mouse_up(point, MouseButton::Left, Modifiers::default());
            window.run_until_parked();
        };
        click(window, "Start turn");
        view.update(window, |v, cx| {
            assert_eq!(v.editor_focus.as_ref().map(|(i, _)| *i), Some(AGENTS - 1));
            v.built_rows.clear();
            v.work.scroll_to(ListOffset {
                item_ix: AGENTS + TASKS - 3,
                offset_in_item: px(0.),
            });
            cx.notify();
        });
        window.run_until_parked();
        view.update(window, |v, _| {
            assert!(
                (1..100).contains(&v.built_rows.len()),
                "task tail window: {}",
                v.built_rows.len()
            );
            assert!(
                v.built_rows.contains(&AGENTS),
                "focused card stays mounted offscreen"
            );
            assert!(
                v.built_rows.contains(&(AGENTS + TASKS + 1)),
                "last task is reachable"
            );
        });
        window.simulate_keystrokes("h i");
        view.update(window, |v, cx| {
            v.work.scroll_to(ListOffset {
                item_ix: AGENTS,
                offset_in_item: px(0.),
            });
            cx.notify();
        });
        window.run_until_parked();
        click(window, "Send");
        assert_eq!(
            *events.borrow(),
            [agents::Event::Start {
                id: "review".into(),
                prompt: "hi".into()
            }]
        );
        click(window, "Dismiss");
        view.update(window, |v, _| assert!(v.editor_focus.is_none()));
    }
}
