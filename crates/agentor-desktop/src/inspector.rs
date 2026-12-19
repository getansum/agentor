//! Single activity overview and independent decision cards for the chat column.
use crate::{
    agents::Agents, context, permission::Permissions, questions::Questions, tasks, theme::*,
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
        Self {
            props: Props::default(),
            pending: false,
            permissions,
            questions,
            agents,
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
    pub fn sync(&mut self, props: Props, cx: &mut Context<Self>) {
        self.permissions
            .update(cx, |view, cx| view.sync(props.requests.clone(), cx));
        self.questions
            .update(cx, |view, cx| view.sync(props.question.clone(), cx));
        self.agents
            .update(cx, |view, cx| view.sync(props.agents.clone(), cx));
        self.props = props;
        cx.notify();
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
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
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
                    .overflow_y_scroll()
                    .border_t_1()
                    .border_color(rgb(EDGE))
                    .child(self.agents.clone())
                    .child(
                        div()
                            .border_t_1()
                            .border_color(rgb(EDGE))
                            .p_2()
                            .child(heading().child("Tasks"))
                            .child(tasks::render(&self.props.tasks)),
                    ),
            )
    }
}
