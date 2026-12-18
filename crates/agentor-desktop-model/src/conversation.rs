//! Transcript projection and scroll policy. No window or runtime state.
use agentor_protocol::{DialogueMessage, SessionPhase, SessionSnapshot};

#[derive(Debug, PartialEq, Eq)]
pub enum Role {
    User,
    Agent,
    Question,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Row {
    Message(usize, Role, String),
    OptionLabel(String),
}

#[derive(Default)]
pub struct ViewModel {
    pub session: Option<i64>,
    pub rows: Vec<Row>,
}

impl ViewModel {
    /// Returns whether to follow the end after replacing the transcript.
    pub fn sync(
        &mut self,
        session: Option<i64>,
        snapshot: Option<SessionSnapshot>,
        submitted: bool,
        distance_from_bottom: f32,
    ) -> bool {
        let follow = self.session != session || submitted || distance_from_bottom <= 4.;
        self.session = session;
        self.rows.clear();
        if let Some(snapshot) = snapshot {
            self.project(snapshot);
        }
        follow
    }

    fn project(&mut self, snapshot: SessionSnapshot) {
        let next = snapshot.messages.len();
        self.rows
            .extend(
                snapshot
                    .messages
                    .into_iter()
                    .enumerate()
                    .map(|(index, item)| match item {
                        DialogueMessage::User(text) => Row::Message(index, Role::User, text),
                        DialogueMessage::Agent(text) => Row::Message(index, Role::Agent, text),
                    }),
            );
        // Reserve the next message ID for the streaming answer, even before its first token.
        if !snapshot.partial_answer.is_empty() {
            self.rows
                .push(Row::Message(next, Role::Agent, snapshot.partial_answer));
        }
        if let SessionPhase::WaitingForAnswer(question) = snapshot.phase {
            self.rows
                .push(Row::Message(next + 1, Role::Question, question.text));
            self.rows.extend(
                question
                    .options
                    .into_iter()
                    .map(|option| Row::OptionLabel(option.label)),
            );
        }
    }
}
