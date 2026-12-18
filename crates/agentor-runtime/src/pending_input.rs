//! Editable input owned by a conversation. The worker claims guidance at a
//! model boundary; the driver claims follow-ups only after successful completion.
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
            changed: tokio::sync::watch::channel(()).0,
            paused: !entries.messages.is_empty(),
            entries,
            journal: Some(Journal { store, id, prior }),
        };
        Ok(())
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

    pub fn clear(&self) -> io::Result<()> {
        let mut state = self.lock();
        let next = state.entries.next;
        state.save(Entries {
            next,
            messages: vec![],
        })?;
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
