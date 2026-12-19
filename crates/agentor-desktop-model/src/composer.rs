//! Draft behavior independent of the editor, window and transport.
use crate::contracts::Attachment;
use std::collections::HashMap;

#[derive(Default, Clone)]
pub struct Props {
    pub current: Option<i64>,
    pub sessions: Vec<i64>,
    pub busy: bool,
    /// Host permits a submission (including Stop). False while awaiting an ack.
    pub enabled: bool,
    /// Permission mode reported by the session.
    pub mode: String,
    pub model: Option<String>,
    pub profile: Option<String>,
    pub models: Vec<String>,
    pub profiles: Vec<String>,
    pub ack: u64,
    pub error: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    ReadOnly,
    ReadWrite,
    Bypass,
}

impl Mode {
    pub const ALL: [Self; 3] = [Self::ReadOnly, Self::ReadWrite, Self::Bypass];
    pub fn label(self) -> &'static str {
        match self {
            Self::ReadOnly => "Read only",
            Self::ReadWrite => "Read/Write",
            Self::Bypass => "Bypass",
        }
    }
}

#[test]
fn modes_have_distinct_labels() {
    for mode in Mode::ALL {
        assert_eq!(
            Mode::ALL.into_iter().find(|m| m.label() == mode.label()),
            Some(mode)
        );
    }
}

#[derive(Clone)]
pub enum Event {
    Send(String, Vec<Attachment>),
    Stop,
    Mode(Mode),
    Model(Option<String>),
    Profile(Option<String>),
}

#[derive(Clone, Copy, PartialEq)]
pub enum Picker {
    Model,
    Profile,
}

impl Picker {
    pub fn options(self, props: &Props) -> (&str, &[String]) {
        match self {
            Self::Model => (
                props.model.as_deref().unwrap_or("Default model"),
                &props.models,
            ),
            Self::Profile => (
                props.profile.as_deref().unwrap_or("Default profile"),
                &props.profiles,
            ),
        }
    }
}

pub struct Submission {
    pub session: i64,
    pub text: String,
}

#[derive(Default)]
pub struct ViewModel {
    pub props: Props,
    pub notice: Option<String>,
    submitted: Option<Submission>,
    attachments: HashMap<i64, Vec<Attachment>>,
}

impl ViewModel {
    pub fn new(props: Props) -> Self {
        Self {
            props,
            ..Self::default()
        }
    }

    /// Returns the draft eligible for clearing, subject to an editor content check.
    pub fn sync(&mut self, props: Props) -> Option<Submission> {
        let previous = std::mem::replace(&mut self.props, props);
        if previous.sessions != self.props.sessions {
            self.attachments
                .retain(|n, _| self.props.sessions.contains(n));
        }
        // A queued action disables submission. Re-enabled without a new ack means
        // the host rejected the event locally, so don't consume a later action's ack.
        if previous.ack == self.props.ack && !self.props.enabled {
            return None;
        }
        let sent = self.submitted.take()?;
        if previous.ack.checked_add(1) != Some(self.props.ack) || self.props.error {
            return None;
        }
        self.attachments.remove(&sent.session);
        Some(sent)
    }

    pub fn attach(&mut self, n: i64, items: impl IntoIterator<Item = Attachment>) {
        if self.props.sessions.contains(&n) && self.submitted.is_none() {
            self.attachments.entry(n).or_default().extend(items);
            self.notice = None;
        }
    }

    pub fn attachments(&self) -> &[Attachment] {
        self.props
            .current
            .and_then(|n| self.attachments.get(&n))
            .map_or(&[], Vec::as_slice)
    }

    pub fn remove(&mut self, index: usize) {
        if self.submitted.is_none()
            && let Some(n) = self.props.current
            && let Some(items) = self.attachments.get_mut(&n)
            && index < items.len()
        {
            items.remove(index);
        }
    }

    pub fn enabled(&self, text: &str) -> bool {
        self.props.enabled
            && self.props.current.is_some()
            && self.submitted.is_none()
            && (self.props.busy || !text.trim().is_empty() || !self.attachments().is_empty())
    }

    pub fn submit(&mut self, text: &str, button: bool) -> Option<Event> {
        if !self.enabled(text) {
            return None;
        }
        if !button && text.trim().is_empty() && self.attachments().is_empty() {
            return None;
        }
        self.notice = None;
        if self.props.busy && button {
            return Some(Event::Stop);
        }
        self.submitted = Some(Submission {
            session: self.props.current?,
            text: text.to_owned(),
        });
        Some(Event::Send(text.to_owned(), self.attachments().to_vec()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready() -> Props {
        Props {
            current: Some(1),
            sessions: vec![1, 2],
            enabled: true,
            ..Props::default()
        }
    }

    #[test]
    fn failed_enqueue_or_import_keeps_prompt_and_images() {
        let mut vm = ViewModel::new(ready());
        vm.attach(1, [Attachment::File("image.png".into())]);
        assert!(matches!(vm.submit("prompt", false), Some(Event::Send(..))));
        assert!(vm.sync(ready()).is_none());
        assert!(vm.sync(Props { ack: 1, ..ready() }).is_none());
        assert!(
            matches!(vm.submit("prompt", false), Some(Event::Send(_, files)) if files.len() == 1)
        );
        assert!(
            vm.sync(Props {
                ack: 2,
                error: true,
                ..ready()
            })
            .is_none()
        );
        assert_eq!(vm.attachments().len(), 1);
        assert!(vm.enabled("prompt"));
    }

    #[test]
    fn only_success_releases_submitted_images() {
        let mut vm = ViewModel::new(ready());
        assert!(!vm.enabled("  "));
        vm.attach(1, [Attachment::File("one".into())]);
        vm.attach(2, [Attachment::File("two".into())]);
        assert!(matches!(vm.submit("", true), Some(Event::Send(_, files)) if files.len() == 1));
        vm.sync(Props {
            enabled: false,
            ..ready()
        });
        vm.remove(0);
        assert_eq!(vm.attachments().len(), 1);
        let sent = vm
            .sync(Props {
                current: Some(2),
                ack: 1,
                ..ready()
            })
            .unwrap();
        assert_eq!(sent.session, 1);
        assert_eq!(vm.attachments().len(), 1);
        vm.sync(Props { ack: 1, ..ready() });
        assert!(vm.attachments().is_empty());
    }

    #[test]
    fn enter_never_stops() {
        let mut vm = ViewModel::new(Props {
            busy: true,
            ..ready()
        });
        assert!(vm.submit("  ", false).is_none());
        assert!(matches!(vm.submit("text", true), Some(Event::Stop)));
        assert!(matches!(vm.submit("text", false), Some(Event::Send(text, _)) if text == "text"));
        assert!(vm.submit("text", false).is_none());
        assert_eq!(
            vm.sync(Props {
                ack: 1,
                busy: true,
                ..ready()
            })
            .unwrap()
            .text,
            "text"
        );
    }
}
