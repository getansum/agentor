//! Single activity overview and independent decision cards for the chat column.
mod goal;

use crate::{
    agents::{Agents, render_heading as agents_heading},
    context,
    decision_card::DecisionCard,
    permission::Permissions,
    questions::Questions,
    tasks,
    theme::*,
};
use agentor_desktop_model::{
    activity::{CriterionStatus, Goal, GoalStatus},
    agents, context as budget, default_model, next_model, permissions, questions, tasks as jobs,
};
use agentor_protocol::{AnswerQuestion, PermissionRequest, Question, SessionPhase};
use gpui::{prelude::*, *};

#[derive(Clone)]
pub enum Event {
    Resolve(permissions::Event),
    Answer(AnswerQuestion),
    NextModel(next_model::Decision),
    DefaultModel(next_model::Decision),
    Agent(agents::Event),
    CancelTask(agentor_protocol::TaskIdentity),
}
#[derive(Default)]
pub struct Props {
    requests: Vec<PermissionRequest>,
    question: Option<Question>,
    offer: Option<next_model::Offer>,
    setting: Option<default_model::Offer>,
    agents: agents::Props,
    goal: Option<Goal>,
    tasks: jobs::Props,
    context: budget::Props,
}
impl Props {
    pub fn new(
        phase: Option<&SessionPhase>,
        requests: Vec<PermissionRequest>,
        agents: agents::Props,
        context: budget::Props,
        goal: Option<Goal>,
        tasks: jobs::Props,
    ) -> Self {
        let question = match phase {
            Some(SessionPhase::WaitingForAnswer(question)) => Some(question.clone()),
            _ => None,
        };
        Self {
            requests,
            question,
            offer: None,
            setting: None,
            agents,
            goal,
            tasks,
            context,
        }
    }

    /// Only the main conversation may be offered a one-time model or a
    /// change of the project setting.
    pub fn with_offers(
        mut self,
        offer: Option<next_model::Offer>,
        setting: Option<default_model::Offer>,
    ) -> Self {
        self.offer = offer;
        self.setting = setting;
        self
    }
}
pub struct Inspector {
    props: Props,
    pending: bool,
    permissions: Entity<Permissions>,
    questions: Entity<Questions>,
    next_model: Entity<DecisionCard<next_model::Offer>>,
    default_model: Entity<DecisionCard<default_model::Offer>>,
    agents: Entity<Agents>,
    work: ListState,
    agent_rows: usize,
    #[cfg(test)]
    built_rows: Vec<usize>,
}
impl EventEmitter<Event> for Inspector {}
impl Inspector {
    pub fn new(w: &mut Window, cx: &mut Context<Self>) -> Self {
        let permissions = cx.new(|cx| Permissions::new(w, cx));
        let questions = cx.new(|cx| Questions::new(w, cx));
        let next_model = cx.new(|_| DecisionCard::default());
        let default_model = cx.new(|_| DecisionCard::default());
        let agents = cx.new(|_| Agents::default());
        cx.subscribe(&permissions, |_, _, e: &permissions::Event, cx| {
            cx.emit(Event::Resolve(e.clone()))
        })
        .detach();
        cx.subscribe(&questions, |_, _, e: &AnswerQuestion, cx| {
            cx.emit(Event::Answer(e.clone()))
        })
        .detach();
        cx.subscribe(&next_model, |_, _, e: &next_model::Decision, cx| {
            cx.emit(Event::NextModel(e.clone()))
        })
        .detach();
        cx.subscribe(&default_model, |_, _, e: &next_model::Decision, cx| {
            cx.emit(Event::DefaultModel(e.clone()))
        })
        .detach();
        cx.subscribe(&agents, |_, _, e: &agents::Event, cx| {
            cx.emit(Event::Agent(e.clone()))
        })
        .detach();
        Self {
            props: Props::default(),
            pending: false,
            permissions,
            questions,
            next_model,
            default_model,
            agents,
            // Agents heading, empty agents, Tasks heading, empty tasks.
            work: ListState::new(4, ListAlignment::Top, px(120.)),
            agent_rows: 1,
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
                offer: None,
                setting: None,
                agents: agents::example(),
                goal: Some(Goal {
                    outcome: "Verify the new Activity layout".into(),
                    status: GoalStatus::Active,
                    criteria: vec![
                        ("Check narrow layouts".into(), CriterionStatus::Verified),
                        ("Run the Desktop tests".into(), CriterionStatus::InProgress),
                        ("Capture the preview".into(), CriterionStatus::Pending),
                    ],
                }),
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
        self.next_model
            .update(cx, |view, cx| view.sync(props.offer.clone(), cx));
        self.default_model
            .update(cx, |view, cx| view.sync(props.setting.clone(), cx));
        self.agents.update(cx, |view, cx| {
            view.sync(std::mem::take(&mut props.agents), cx);
        });
        match (self.props.goal.is_some(), props.goal.is_some()) {
            (false, true) => self.work.splice(0..0, 1),
            (true, false) => self.work.splice(0..1, 0),
            _ => {}
        }
        let goal_rows = usize::from(props.goal.is_some());
        let agent_rows = self.agents.read(cx).row_count();
        if self.agent_rows != agent_rows {
            let shared = self.agent_rows.min(agent_rows);
            self.work.splice(
                goal_rows + 1 + shared..goal_rows + 1 + self.agent_rows,
                agent_rows - shared,
            );
            self.agent_rows = agent_rows;
        }
        let old_tasks = self.props.tasks.tasks.len().max(1);
        let new_tasks = props.tasks.tasks.len().max(1);
        if old_tasks != new_tasks {
            let start = goal_rows + self.agent_rows + 2;
            let shared = old_tasks.min(new_tasks);
            self.work
                .splice(start + shared..start + old_tasks, new_tasks - shared);
        }
        self.props = props;
        cx.notify();
    }

    fn work_row(&mut self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        #[cfg(test)]
        self.built_rows.push(index);
        let goal_rows = usize::from(self.props.goal.is_some());
        if let Some(goal) = self.props.goal.as_ref().filter(|_| index == 0) {
            return goal::render(goal).into_any_element();
        }
        match index - goal_rows {
            0 => agents_heading().into_any_element(),
            i if i <= self.agent_rows => self
                .agents
                .update(cx, |agents, cx| agents.render_row(i - 1, cx)),
            i if i == self.agent_rows + 1 => tasks::render_heading().into_any_element(),
            i => {
                let task = i - self.agent_rows - 2;
                tasks::render_row(&self.props.tasks, task, self.pending, |id| {
                    cx.listener(move |_, _, _, cx| cx.emit(Event::CancelTask(id)))
                })
                .into_any_element()
            }
        }
    }

    pub fn decisions(&self) -> Option<Stateful<Div>> {
        let permission = !self.props.requests.is_empty();
        let question = self.props.question.is_some();
        let offer = self.props.offer.is_some();
        let setting = self.props.setting.is_some();
        (!self.pending && (permission || question || offer || setting)).then(|| {
            div()
                .id("chat-decisions")
                .mx(px(16.))
                .my_1()
                .max_h(px(210.))
                .overflow_y_scroll()
                .when(permission, |s| s.child(self.permissions.clone()))
                .when(question, |s| s.child(self.questions.clone()))
                .when(offer, |s| s.child(self.next_model.clone()))
                .when(setting, |s| s.child(self.default_model.clone()))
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
    fn example_progress_counts_only_verified_criteria(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let (_, window) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Inspector::example(window, cx));
            let panel = cx.new(|_| ActivityPanel(view));
            gpui_component::Root::new(panel, window, cx)
        });
        window.simulate_resize(size(px(392.), px(800.)));
        window.run_until_parked();
        let track = window.debug_bounds("goal-progress").unwrap().size.width;
        let fill = window.debug_bounds("goal-fill").unwrap().size.width;
        assert!(track > px(0.));
        assert!((fill * 3. - track).abs() <= px(2.));
    }

    #[gpui::test]
    fn cancel_targets_the_selected_active_task(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let events = Rc::new(RefCell::new(Vec::new()));
        let mut state =
            agentor_desktop_model::fixtures::state(agentor_protocol::SessionPhase::Idle);
        state.tasks = jobs::example().tasks;
        state.tasks[3].status = agentor_protocol::TaskState::Cancelling;
        state.tasks[4].status = agentor_protocol::TaskState::Queued;
        let monitor = state.tasks[2].id;
        let process = state.tasks[4].id;
        state.tasks.reverse();
        let tasks = jobs::Props::new(&state, |id| {
            (id == process).then(|| format!("cargo test -- {}", "long-filter".repeat(80)))
        });
        let (_, window) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| {
                let mut view = Inspector::new(window, cx);
                view.sync(
                    Props {
                        tasks,
                        ..Props::default()
                    },
                    cx,
                );
                view
            });
            let log = events.clone();
            cx.subscribe(&view, move |_, _, e: &Event, _| {
                if let Event::CancelTask(id) = e {
                    log.borrow_mut().push(*id);
                }
            })
            .detach();
            let panel = cx.new(|_| ActivityPanel(view));
            gpui_component::Root::new(panel, window, cx)
        });
        let width = px(210.);
        window.simulate_resize(size(width, px(680.)));
        window.run_until_parked();
        for label in ["cancel-task-0", "cancel-task-1", "cancel-task-3"] {
            assert!(window.debug_bounds(label).is_none());
        }
        for label in ["cancel-task-2", "cancel-task-4"] {
            let bounds = window.debug_bounds(label).expect(label);
            assert!(
                bounds.left() >= px(0.) && bounds.right() <= width,
                "{label}: {bounds:?}"
            );
            let point = bounds.center();
            window.simulate_mouse_down(point, MouseButton::Left, Modifiers::default());
            window.simulate_mouse_up(point, MouseButton::Left, Modifiers::default());
            window.run_until_parked();
        }
        assert_eq!(*events.borrow(), [monitor, process]);
    }

    #[gpui::test]
    fn work_lists_build_only_a_window_and_open_the_selected_agent(cx: &mut TestAppContext) {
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
        click(window, "agent-review");
        assert_eq!(*events.borrow(), [agents::Event::Inspect("review".into())]);
        view.update(window, |v, cx| {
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
                v.built_rows.contains(&(AGENTS + TASKS + 1)),
                "last task is reachable"
            );
        });
    }
}
