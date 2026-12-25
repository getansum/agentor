//! Notes on live state, kept where the model first saw them. A note that moved to the
//! end of every request would rewrite the end of the previous one, and providers that
//! cache whole requests could then never extend their cache. Request-only: the journal
//! does not contain them, and a restored session delivers the current notes again.
use std::{borrow::Cow, collections::BTreeMap};

use agentor_model::Message;

const HEADER: &str = "[Agentor status at this point, not part of the content above]";

/// Appends a harness note that stays with the message in later requests.
pub(super) fn append(content: &mut String, note: &str) {
    if !content.is_empty() {
        content.push_str("\n\n");
    }
    content.push_str(HEADER);
    content.push('\n');
    content.push_str(note);
}

/// Notes by position of their message in the full history.
#[derive(Clone, Default)]
pub(in crate::session) struct Pins(BTreeMap<usize, String>);

impl Pins {
    /// Attaches `note` to the last message unless the latest note since `from` already
    /// says the same. Returns false if that message cannot carry a note.
    pub(in crate::session) fn deliver(
        &mut self,
        messages: &[Message],
        from: usize,
        note: String,
    ) -> bool {
        let Some((last, message)) = messages.iter().enumerate().next_back() else {
            return false;
        };
        // A repeated request replaces what its failed attempt had attached.
        self.truncate(last);
        let shown = self.0.range(from.min(last)..).next_back();
        if note.is_empty() || shown.is_some_and(|(_, shown)| *shown == note) {
            return true;
        }
        if matches!(message, Message::Assistant(_) | Message::System { .. }) {
            return false;
        }
        self.0.insert(last, note);
        true
    }

    /// Forget notes of messages removed from the end of the history.
    pub(in crate::session) fn truncate(&mut self, len: usize) {
        self.0.split_off(&len);
    }

    pub(in crate::session) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The notes that messages from `start` on carry.
    pub(super) fn since(&self, start: usize) -> Vec<&str> {
        self.0.range(start..).map(|(_, note)| &**note).collect()
    }

    /// Writes the notes into `view`, which shows the history from `start` on.
    pub(super) fn apply(&self, view: &mut Cow<'_, [Message]>, start: usize) {
        for (index, note) in self.0.range(start..) {
            if index - start >= view.len() {
                break;
            }
            match &mut view.to_mut()[index - start] {
                Message::User { content }
                | Message::UserMedia { content, .. }
                | Message::Steering { content, .. } => append(content, note),
                Message::Tool(result) => append(&mut result.content, note),
                Message::Assistant(_) | Message::System { .. } => {}
            }
        }
    }
}
