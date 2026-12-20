//! Project preferences are local. Agent choices always reflect the last runtime snapshot.
use crate::composer::Picker;
use agentor_protocol::PathRule;

#[derive(Clone)]
pub enum RuleAction {
    Refresh,
    Set(PathRule),
    Remove(PathRule),
}

#[derive(Clone, Default, PartialEq)]
pub struct Props {
    pub project: String,
    pub sidebar: bool,
    pub activity: Option<bool>,
    pub notifications: bool,
    pub current: Option<i64>,
    pub busy: bool,
    pub pending: bool,
    pub mode: String,
    pub model: Option<String>,
    pub models: Vec<String>,
    pub profile: Option<String>,
    pub profiles: Vec<String>,
    pub error: Option<String>,
}

#[derive(Clone)]
pub enum Event {
    Close,
    InspectRuns,
    Rules(RuleAction),
    Sidebar(bool),
    Activity(Option<bool>),
    Notifications(bool),
    Choose(i64, Picker, Option<String>),
}

impl Props {
    pub fn editable(&self) -> bool {
        self.current.is_some() && !self.pending
    }

    pub fn choices(&self, picker: Picker) -> (Option<&str>, &[String]) {
        match picker {
            Picker::Model => (self.model.as_deref(), &self.models),
            Picker::Profile => (self.profile.as_deref(), &self.profiles),
        }
    }

    /// A click may outlive the session or available choices it was rendered for.
    pub fn accepts(&self, session: i64, picker: Picker, value: Option<&str>) -> bool {
        let (current, choices) = self.choices(picker);
        self.editable()
            && self.current == Some(session)
            && value != current
            && value.is_none_or(|name| choices.iter().any(|item| item == name))
    }
}

#[test]
fn current_session_accepts_available_changes_even_while_busy() {
    let mut props = Props {
        current: Some(2),
        models: vec!["local".into()],
        profile: Some("review".into()),
        ..Default::default()
    };
    let model = Some("local");
    assert!(props.accepts(2, Picker::Model, model));
    assert!(!props.accepts(1, Picker::Model, model));
    assert!(!props.accepts(2, Picker::Profile, model));
    assert!(props.accepts(2, Picker::Profile, None));
    assert!(!props.accepts(2, Picker::Model, None));
    props.pending = true;
    assert!(!props.accepts(2, Picker::Model, model));
    props.pending = false;
    props.busy = true;
    assert!(props.accepts(2, Picker::Profile, None));
    assert!(props.accepts(2, Picker::Model, model));
}
