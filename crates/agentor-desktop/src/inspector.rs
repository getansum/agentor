//! Composition of the right rail. Decisions are emitted to the coordinator only.
use crate::{
    activity, agents::Agents, context, permission::Permissions, questions::Questions, tasks,
    theme::*,
};
use agentor_desktop_model::{
    activity::Activity, agents, context as budget, permissions, questions, tasks as jobs,
};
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
    activity: Activity,
    agents: agents::Props,
    tasks: jobs::Props,
    context: budget::Props,
}
impl Props {
    pub fn from_snapshot(
        snapshot: Option<&SessionSnapshot>,
        requests: Vec<PermissionRequest>,
        activity: Activity,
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
            activity,
            agents,
            tasks: snapshot.map(jobs::Props::from).unwrap_or_default(),
            context,
        }
    }
    pub fn attention(&self) -> bool {
        !self.requests.is_empty() || self.question.is_some()
    }
}
#[derive(Clone, Copy, PartialEq)]
enum Section {
    Permissions,
    Activity,
    Agents,
    Questions,
    Tasks,
    Context,
}
pub struct Inspector {
    props: Props,
    selected: Section,
    pending: bool,
    permissions: Entity<crate::permission::Permissions>,
    questions: Entity<crate::questions::Questions>,
    agents: Entity<crate::agents::Agents>,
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
            selected: Section::Activity,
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
                activity: Activity {
                    active: None,
                    recent: ["Completed · read".into(), "Failed · search".into()].into(),
                },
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
        if self.props.requests.is_empty() && !props.requests.is_empty() {
            self.selected = Section::Permissions;
        } else if props.requests.is_empty()
            && props.question.is_some()
            && (self.props.question.is_none() || self.selected == Section::Permissions)
        {
            self.selected = Section::Questions;
        }
        self.permissions
            .update(cx, |view, cx| view.sync(props.requests.clone(), cx));
        self.questions
            .update(cx, |view, cx| view.sync(props.question.clone(), cx));
        self.agents
            .update(cx, |view, cx| view.sync(props.agents.clone(), cx));
        self.props = props;
        cx.notify();
    }
}
impl Render for Inspector {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut tabs = div()
            .flex()
            .flex_wrap()
            .gap(px(4.))
            .p_2()
            .border_b_1()
            .border_color(rgb(EDGE));
        for (section, label, count) in [
            (
                Section::Permissions,
                "Permissions",
                self.props.requests.len(),
            ),
            (Section::Activity, "Tools", 0),
            (Section::Agents, "Agents", 0),
            (
                Section::Questions,
                "Questions",
                usize::from(self.props.question.is_some()),
            ),
            (Section::Tasks, "Tasks", 0),
            (Section::Context, "Context", 0),
        ] {
            tabs = tabs.child(
                row(CONTROL)
                    .id(label)
                    .px(px(6.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .when(section == self.selected, |s| s.bg(rgb(SELECTED)))
                    .hover(|s| s.bg(rgb(RAISED)))
                    .child(label)
                    .when(count > 0, |s| {
                        s.child(div().text_color(rgb(AMBER)).child(count.to_string()))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected = section;
                        cx.notify();
                    })),
            );
        }
        let body = match self.selected {
            Section::Permissions => self.permissions.clone().into_any_element(),
            Section::Activity => activity::render(&self.props.activity).into_any_element(),
            Section::Questions => self.questions.clone().into_any_element(),
            Section::Agents => self.agents.clone().into_any_element(),
            Section::Tasks => tasks::render(&self.props.tasks).into_any_element(),
            Section::Context => context::render(&self.props.context).into_any_element(),
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(tabs)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .id(("panel", self.selected as usize))
                    .overflow_y_scroll()
                    .when(!self.pending, |s| s.child(body))
                    .when(self.pending, |s| s.child("Updating…")),
            )
    }
}
