//! Editable input owned by a conversation. The worker claims guidance at a
//! model boundary; the driver claims follow-ups only after successful completion.
use agentor_protocol::{Question, QuestionId};
use agentor_storage::{SessionId, SessionStore};
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::Path,
    sync::{Arc, Mutex},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputKind {
    Steer,
    Next,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingMessage {
    pub id: u64,
    pub kind: InputKind,
    pub text: String,
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct Entries {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    question: Option<Question>,
    next: u64,
    messages: Vec<PendingMessage>,
}

struct Journal {
    store: SessionStore,
    id: SessionId,
    prior: Option<Vec<u8>>,
}

#[derive(Default)]
struct State {
    interactive: bool,
    changed: tokio::sync::watch::Sender<()>,
    entries: Entries,
    paused: bool,
    journal: Option<Journal>,
}

#[derive(Default, Clone)]
pub struct PendingInput(Arc<Mutex<State>>);

impl PendingInput {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn restore(&self, path: &Path, id: SessionId) -> io::Result<()> {
        let store = SessionStore::open(path).map_err(io::Error::other)?;
        let prior = store.pending_input(&id).map_err(io::Error::other)?;
        let entries: Entries = prior
            .as_deref()
            .map(serde_json::from_slice)
            .transpose()?
            .unwrap_or_default();
        *self.lock() = State {
            interactive: false,
            changed: tokio::sync::watch::channel(()).0,
            paused: !entries.messages.is_empty(),
            entries,
            journal: Some(Journal { store, id, prior }),
        };
        Ok(())
    }

    /// Enable nonblocking questions only for hosts with an interactive answer route.
    pub fn enable_deferred_questions(&self) {
        self.lock().interactive = true;
    }

    pub fn question(&self) -> Option<Question> {
        self.lock().entries.question.clone()
    }

    /// A single outstanding question per conversation. Noninteractive hosts pause as usual.
    pub(crate) fn deferred_enabled(&self) -> bool {
        self.lock().interactive
    }

    pub(crate) fn defer(&self, question: &Question) -> io::Result<QuestionId> {
        let mut state = self.lock();
        if let Some(q) = &state.entries.question {
            return Err(io::Error::other(format!(
                "Question {} still pending; withdraw it only if obsolete",
                q.id.0
            )));
        }
        let mut entries = state.entries.clone();
        entries.next += 1;
        let id = QuestionId(entries.next);
        entries.question = Some(Question {
            id,
            ..question.clone()
        });
        state.save(entries)?;
        Ok(id)
    }

    pub(crate) fn withdraw(&self, id: QuestionId) -> io::Result<()> {
        let mut state = self.lock();
        let mut entries = state.entries.clone();
        if entries.question.take().is_none_or(|q| q.id != id) {
            return Err(io::Error::other(
                "Question no longer pending or ID mismatch",
            ));
        }
        state.save(entries)
    }

    /// Answer and withdrawal compete under the same lock and durable queue CAS.
    pub fn answer(&self, id: QuestionId, text: &str) -> io::Result<()> {
        let mut state = self.lock();
        let mut entries = state.entries.clone();
        let q = entries
            .question
            .take()
            .filter(|q| q.id == id)
            .ok_or_else(|| io::Error::other("Question no longer pending or ID mismatch"))?;
        let answer = crate::parse_answer(&q, text).map_err(io::Error::other)?;
        entries.next += 1;
        entries.messages.push(PendingMessage {
            id: entries.next,
            kind: InputKind::Steer,
            text: format!(
                "Answer to deferred question #{}: {}",
                id.0,
                serde_json::to_string(&answer)?
            ),
        });
        state.save(entries)
    }

    pub fn snapshot(&self) -> (bool, Vec<PendingMessage>) {
        let state = self.lock();
        (state.paused, state.entries.messages.clone())
    }

    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<()> {
        self.lock().changed.subscribe()
    }

    pub fn pause(&self, paused: bool) {
        let mut state = self.lock();
        state.paused = paused;
        state.changed.send_replace(());
    }

    pub fn push(&self, kind: InputKind, text: String) -> io::Result<u64> {
        let mut state = self.lock();
        let mut entries = state.entries.clone();
        entries.next += 1;
        let id = entries.next;
        entries.messages.push(PendingMessage { id, kind, text });
        state.save(entries)?;
        Ok(id)
    }

    pub fn remove(&self, id: u64) -> io::Result<Option<PendingMessage>> {
        self.lock().take(|item| item.id == id)
    }

    /// Replace in place without changing priority or reviving an already delivered message.
    pub fn edit(&self, id: u64, text: String) -> io::Result<bool> {
        let mut state = self.lock();
        let mut entries = state.entries.clone();
        let Some(item) = entries.messages.iter_mut().find(|item| item.id == id) else {
            return Ok(false);
        };
        item.text = text;
        state.save(entries)?;
        Ok(true)
    }

    pub fn clear(&self) -> io::Result<()> {
        let mut state = self.lock();
        let mut entries = state.entries.clone();
        entries.messages.clear();
        state.save(entries)?;
        state.paused = false;
        Ok(())
    }

    /// Start the replacement turn with the oldest pending correction, leaving
    /// the urgent instruction last in that same request. Never unpause work.
    pub fn redirect(&self, text: String) -> io::Result<String> {
        let mut state = self.lock();
        if state.paused {
            return Ok(text);
        }
        let Some(index) = state
            .entries
            .messages
            .iter()
            .position(|item| item.kind == InputKind::Steer)
        else {
            return Ok(text);
        };
        let mut entries = state.entries.clone();
        let first = entries.messages.remove(index);
        entries.next += 1;
        entries.messages.push(PendingMessage {
            id: entries.next,
            kind: InputKind::Steer,
            text,
        });
        state.save(entries)?;
        Ok(first.text)
    }

    /// Late guidance has priority over independent follow-ups. A paused
    /// queue never implicitly supplies a question or permission answer.
    pub fn take_next(&self) -> io::Result<Option<PendingMessage>> {
        let mut state = self.lock();
        if state.paused {
            return Ok(None);
        }
        if let Some(item) = state.take(|item| item.kind == InputKind::Steer)? {
            return Ok(Some(item));
        }
        state.take(|_| true)
    }

    pub(crate) fn guidance(&self) -> io::Result<Vec<PendingMessage>> {
        let mut state = self.lock();
        if state.paused
            || !state
                .entries
                .messages
                .iter()
                .any(|item| item.kind == InputKind::Steer)
        {
            return Ok(vec![]);
        }
        let mut entries = state.entries.clone();
        let guidance = entries
            .messages
            .extract_if(.., |item| item.kind == InputKind::Steer)
            .collect();
        state.save(entries)?;
        Ok(guidance)
    }
}

impl State {
    fn take(
        &mut self,
        predicate: impl Fn(&PendingMessage) -> bool,
    ) -> io::Result<Option<PendingMessage>> {
        let Some(index) = self.entries.messages.iter().position(predicate) else {
            return Ok(None);
        };
        let mut entries = self.entries.clone();
        let item = entries.messages.remove(index);
        self.save(entries)?;
        Ok(Some(item))
    }

    fn save(&mut self, entries: Entries) -> io::Result<()> {
        if let Some(journal) = &mut self.journal {
            let bytes = serde_json::to_vec(&entries)?;
            if !journal
                .store
                .replace_pending_input(&journal.id, journal.prior.as_deref(), &bytes)
                .map_err(io::Error::other)?
            {
                return Err(io::Error::other(
                    "Input queue changed in another session. Reopen this conversation.",
                ));
            }
            journal.prior = Some(bytes);
        }
        self.entries = entries;
        self.changed.send_replace(());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deferred_answer_and_withdraw_are_exclusive_across_restarts()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sessions.db");
        let key = SessionStore::open(&path)?
            .register_session("project", None)?
            .id;
        let queue = PendingInput::default();
        queue.restore(&path, key.clone())?;
        queue.enable_deferred_questions();
        let question = Question {
            id: QuestionId(0),
            text: "Which format?".into(),
            multiple: false,
            options: vec![agentor_protocol::QuestionOption {
                id: "json".into(),
                label: "JSON".into(),
            }],
        };
        let id = queue.defer(&question)?;
        assert!(queue.defer(&question).is_err());
        assert!(queue.answer(id, "2").is_err());
        queue.clear()?;
        let other = PendingInput::default();
        other.restore(&path, key.clone())?;
        assert_eq!(other.question().unwrap().id, id);
        queue.answer(id, "1")?;
        assert!(other.withdraw(id).is_err());
        assert!(queue.withdraw(id).is_err());
        let next = queue.defer(&question)?;
        assert!(queue.withdraw(id).is_err());
        queue.withdraw(next)?;
        assert!(queue.answer(next, "late").is_err());
        other.restore(&path, key)?;
        assert!(other.question().is_none());
        other.pause(false);
        let replies = other.guidance()?;
        assert_eq!(replies.len(), 1);
        assert!(replies[0].text.contains("json"));
        Ok(())
    }

    #[test]
    fn edits_keep_order_and_cannot_resurrect_delivered_guidance() -> io::Result<()> {
        let queue = PendingInput::default();
        let first = queue.push(InputKind::Steer, "old".into())?;
        queue.push(InputKind::Steer, "second".into())?;
        assert!(queue.edit(first, "new".into())?);
        let delivered = queue.guidance()?;
        assert_eq!(
            delivered
                .iter()
                .map(|m| m.text.as_str())
                .collect::<Vec<_>>(),
            ["new", "second"]
        );
        assert!(!queue.edit(first, "late".into())?);
        assert!(queue.take_next()?.is_none());
        Ok(())
    }

    #[test]
    fn urgent_redirect_preserves_order_and_respects_pause() -> io::Result<()> {
        let queue = PendingInput::default();
        queue.push(InputKind::Next, "later".into())?;
        queue.push(InputKind::Steer, "first".into())?;
        queue.push(InputKind::Steer, "second".into())?;
        assert_eq!(queue.redirect("now".into())?, "first");
        assert_eq!(
            queue
                .guidance()?
                .into_iter()
                .map(|item| item.text)
                .collect::<Vec<_>>(),
            ["second", "now"]
        );
        queue.pause(true);
        assert_eq!(queue.redirect("urgent".into())?, "urgent");
        assert!(queue.take_next()?.is_none());
        queue.pause(false);
        assert_eq!(queue.take_next()?.unwrap().text, "later");
        Ok(())
    }

    #[test]
    fn restored_messages_are_paused_and_isolated_and_never_claimed_twice()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sessions.db");
        let mut store = SessionStore::open(&path)?;
        let first = store.register_session("project", None)?.id;
        let other = store.register_session("other", None)?.id;
        let queue = PendingInput::default();
        queue.restore(&path, first.clone())?;
        queue.push(InputKind::Next, "later".into())?;
        let id = queue.push(InputKind::Steer, "change".into())?;
        queue.push(InputKind::Steer, "more".into())?;
        assert_eq!(queue.remove(id)?.unwrap().text, "change");
        let stale = PendingInput::default();
        stale.restore(&path, first.clone())?;
        assert!(stale.take_next()?.is_none());
        assert!(stale.guidance()?.is_empty());
        assert_eq!(queue.guidance()?[0].text, "more");
        stale.pause(false);
        assert!(stale.take_next().is_err());
        let reopened = PendingInput::default();
        reopened.restore(&path, first)?;
        reopened.pause(false);
        assert_eq!(reopened.take_next()?.unwrap().text, "later");
        assert!(reopened.take_next()?.is_none());
        assert!(store.pending_input(&other)?.is_none());
        Ok(())
    }
}
