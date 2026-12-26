//! Draft behavior independent of the editor, window and transport.
use crate::contracts::{Attachment, Unsent};
use agentor_protocol::{CommandName, OperatorCommand, ReasoningEffort};
use std::collections::HashMap;

#[derive(Default, Clone)]
pub struct Props {
    pub current: Option<i64>,
    pub sessions: Vec<i64>,
    pub busy: bool,
    /// Host permits a submission (including Stop). False while awaiting an ack.
    pub enabled: bool,
    /// Mode controls have their own delivery path, independent of submission.
    pub mode_enabled: bool,
    pub fixed_configuration: bool,
    /// Whether this editor accepts local slash commands (main chat only).
    pub commands: bool,
    pub workspace_files: Option<std::sync::Arc<Vec<String>>>,
    pub send_blocked: bool,
    pub attachments_blocked: bool,
    /// Permission mode reported by the session.
    pub mode: String,
    pub model: Option<String>,
    pub profile: Option<String>,
    pub models: Vec<ModelOption>,
    pub profiles: Vec<String>,
    pub effort: Option<ReasoningEffort>,
    /// The model of new chats; `None` where it cannot be changed.
    pub default_model: Option<crate::default_model::Props>,
    pub ack: u64,
    pub error: bool,
    /// The latest message to put back into its draft.
    pub unsent: Option<Unsent>,
}

/// Available effort levels for a concrete model, independent of current selection.
#[derive(Clone, PartialEq, Eq)]
pub struct ModelOption {
    pub key: String,
    pub configured_effort: Option<ReasoningEffort>,
    pub efforts: Vec<ReasoningEffort>,
}

impl ModelOption {
    pub fn effort_options(&self) -> impl Iterator<Item = (String, Option<ReasoningEffort>)> + '_ {
        let default = self.configured_effort.map_or_else(
            || "Default effort".into(),
            |effort| format!("Default effort ({effort})"),
        );
        std::iter::once((default, None)).chain(
            self.efforts
                .iter()
                .map(|&effort| (effort.to_string(), Some(effort))),
        )
    }
}

/// One selection from the model menu. An absent effort selects the model default.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelSelection {
    pub model: Option<String>,
    pub effort: Option<ReasoningEffort>,
}

impl Props {
    pub fn model_label(&self) -> String {
        let Some(key) = &self.model else {
            return "Default model".into();
        };
        let effort = self.effort.or_else(|| {
            self.models
                .iter()
                .find(|model| &model.key == key)?
                .configured_effort
        });
        effort.map_or_else(|| key.clone(), |effort| format!("{key} · {effort}"))
    }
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
    Command(OperatorCommand),
    Stop,
    Mode(Mode),
    Model(ModelSelection),
    /// A change of the model of new chats; this chat keeps its own.
    DefaultModel(crate::default_model::Change),
    Profile(Option<String>),
}

pub struct Submission {
    pub session: i64,
    pub text: String,
}

#[derive(Default)]
pub struct ViewModel {
    pub props: Props,
    pub notice: Option<String>,
    submitted: Option<(Submission, bool)>,
    returned: u64,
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
        let (sent, message) = self.submitted.take()?;
        if previous.ack.checked_add(1) != Some(self.props.ack) || self.props.error {
            return None;
        }
        if message {
            self.attachments.remove(&sent.session);
        }
        Some(sent)
    }

    /// The refused message to put back, once, after [`Self::sync`]. Its
    /// attachments return to the draft here; the editor owns the text.
    pub fn take_unsent(&mut self) -> Option<Submission> {
        let unsent = self.props.unsent.as_ref()?;
        if unsent.sequence <= self.returned {
            return None;
        }
        self.returned = unsent.sequence;
        let (session, text) = (unsent.session, unsent.text.clone());
        let attachments = unsent.attachments.clone();
        if !self.props.sessions.contains(&session) {
            return None;
        }
        let files = self.attachments.entry(session).or_default();
        // The draft may still hold them when its receipt was an error.
        if *files != attachments {
            files.splice(0..0, attachments);
        }
        Some(Submission { session, text })
    }

    pub fn can_attach(&self) -> bool {
        !self.props.attachments_blocked && self.submitted.is_none() && self.props.current.is_some()
    }

    pub fn attach(&mut self, n: i64, items: impl IntoIterator<Item = Attachment>) {
        if !self.props.attachments_blocked
            && self.props.sessions.contains(&n)
            && self.submitted.is_none()
        {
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
            && (self.props.busy || self.can_send(text))
    }

    pub fn suggestions<'a>(&self, text: &'a str) -> impl Iterator<Item = CommandName> + 'a {
        CommandName::suggestions(if self.props.commands { text } else { "" })
    }

    pub fn can_queue(&self, text: &str) -> bool {
        self.can_send(text)
            && (!self.props.commands || OperatorCommand::parse(text).is_none())
            && self.suggestions(text).next().is_none()
    }

    pub fn can_send(&self, text: &str) -> bool {
        !self.props.send_blocked
            && (!text.trim().is_empty() || !self.attachments().is_empty())
            && (!self.props.attachments_blocked || self.attachments().is_empty())
    }

    pub fn submit(&mut self, text: &str, button: bool) -> Option<Event> {
        if !self.enabled(text) {
            return None;
        }
        if self.props.busy && button {
            return Some(Event::Stop);
        }
        let event = if self.props.commands
            && let Some(command) = OperatorCommand::parse(text)
        {
            match command {
                Ok(command) => Event::Command(command),
                Err(error) => {
                    self.notice = Some(error.into());
                    return None;
                }
            }
        } else {
            if !self.can_send(text) {
                return None;
            }
            if self.suggestions(text).next().is_some() {
                self.notice = Some("Choose a command or type its full name.".into());
                return None;
            }
            Event::Send(text.to_owned(), self.attachments().to_vec())
        };
        self.notice = None;
        self.submitted = Some((
            Submission {
                session: self.props.current?,
                text: text.to_owned(),
            },
            matches!(event, Event::Send(..)),
        ));
        Some(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_default_is_distinct_from_explicit_none() {
        use ReasoningEffort::{High, Low, None as Disabled};
        let mut props = Props {
            model: Some("a".into()),
            models: vec![
                ModelOption {
                    key: "a".into(),
                    configured_effort: Some(Low),
                    efforts: vec![Disabled, Low],
                },
                ModelOption {
                    key: "b".into(),
                    configured_effort: None,
                    efforts: vec![High],
                },
                ModelOption {
                    key: "c".into(),
                    configured_effort: None,
                    efforts: vec![],
                },
            ],
            ..Props::default()
        };
        assert_eq!(
            props.models[0].effort_options().collect::<Vec<_>>(),
            [
                ("Default effort (low)".into(), None),
                ("none".into(), Some(Disabled)),
                ("low".into(), Some(Low))
            ]
        );
        assert_eq!(
            props.models[1]
                .effort_options()
                .map(|(_, effort)| effort)
                .collect::<Vec<_>>(),
            [None, Some(High)]
        );
        assert_eq!(props.models[2].effort_options().count(), 1);
        assert_eq!(props.model_label(), "a · low");
        props.effort = Some(Disabled);
        assert_eq!(props.model_label(), "a · none");
    }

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
    fn a_refused_message_returns_to_its_own_draft_once() {
        let mut vm = ViewModel::new(ready());
        let refused = Props {
            current: Some(2),
            unsent: Some(Unsent {
                sequence: 1,
                session: 1,
                text: "prompt".into(),
                attachments: vec![Attachment::File("one".into())],
            }),
            ..ready()
        };
        vm.sync(refused.clone());
        let draft = vm.take_unsent().unwrap();
        assert_eq!((draft.session, draft.text.as_str()), (1, "prompt"));
        assert!(vm.attachments().is_empty(), "the visible chat is another");
        vm.sync(refused.clone());
        assert!(
            vm.take_unsent().is_none(),
            "a repeated snapshot adds nothing"
        );
        vm.sync(Props {
            current: Some(1),
            ..refused
        });
        assert_eq!(vm.attachments().len(), 1);
    }

    #[test]
    fn local_commands_keep_attachments_and_clear_only_after_success() {
        let props = Props {
            commands: true,
            ..ready()
        };
        let mut vm = ViewModel::new(props.clone());
        vm.attach(1, [Attachment::File("draft.png".into())]);
        assert_eq!(vm.suggestions("/").count(), CommandName::ALL.len());
        assert_eq!(vm.suggestions("/tr").next(), Some(CommandName::Trust));
        assert!(!vm.can_queue("/trust session"));
        assert!(vm.submit("/trust extra", false).is_none());
        assert!(!vm.can_queue("/compact"));
        assert!(vm.submit("/refresh-models extra", false).is_none());
        assert!(vm.notice.is_some());
        assert!(matches!(
            vm.submit("/compact", false),
            Some(Event::Command(OperatorCommand::Compact))
        ));
        assert!(
            vm.sync(Props {
                ack: 1,
                error: true,
                ..props.clone()
            })
            .is_none()
        );
        assert!(matches!(
            vm.submit("/model refresh", false),
            Some(Event::Command(OperatorCommand::RefreshModels))
        ));
        let cleared = vm.sync(Props { ack: 2, ..props }).unwrap();
        assert_eq!(
            (cleared.session, cleared.text.as_str()),
            (1, "/model refresh")
        );
        assert_eq!(vm.attachments().len(), 1);
    }

    #[test]
    fn cancelled_trust_prompt_keeps_the_draft_available_for_retry() {
        let props = Props {
            commands: true,
            ..ready()
        };
        let mut vm = ViewModel::new(props.clone());
        let text = "/trust session";
        assert!(matches!(
            vm.submit(text, false),
            Some(Event::Command(OperatorCommand::Trust(_)))
        ));
        assert!(
            vm.sync(Props {
                enabled: false,
                ..props.clone()
            })
            .is_none()
        );
        assert!(!vm.enabled(text));
        assert!(vm.sync(props).is_none());
        assert!(vm.enabled(text));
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
