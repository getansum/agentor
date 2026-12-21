//! Editable input owned by a conversation. The worker claims guidance at a
//! model boundary; the driver claims follow-ups only after successful completion.
use agentor_protocol::{AnswerQuestion, ImageRef, Question, QuestionId};
use agentor_storage::SessionId;
#[cfg(test)]
use agentor_storage::SessionStore;
use serde::{Deserialize, Serialize};
#[cfg(test)]
use std::path::Path;
use std::{
    io,
    sync::{Arc, Mutex},
};

use crate::journal::SharedSessionStore;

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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageRef>,
}

const ANSWER_PREFIX: &str = "Answer to deferred question #";

impl PendingMessage {
    /// Recognize the exact queued representation for display only. Messages are editable.
    pub fn deferred_answer(text: &str) -> Option<AnswerQuestion> {
        let (id, json) = text.strip_prefix(ANSWER_PREFIX)?.split_once(": ")?;
        let answer = serde_json::from_str(json).ok()?;
        let question_id = QuestionId(id.parse().ok()?);
        (serde_json::to_string(&answer).ok()? == json && question_id.0.to_string() == id).then_some(
            AnswerQuestion {
                question_id,
                answer,
            },
        )
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct Entries {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    question: Option<Question>,
    next: u64,
    messages: Vec<PendingMessage>,
    // Durable leases: a crash can make the outcome unknown, never pending again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    handoffs: Vec<PendingMessage>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    replacements: std::collections::BTreeMap<u64, Vec<u64>>,
}

struct Journal {
    store: SharedSessionStore,
    id: SessionId,
    prior: Option<Vec<u8>>,
}

#[derive(Default)]
struct State {
    interactive: bool,
    changed: tokio::sync::watch::Sender<()>,
    entries: Entries,
    // Only the process which claimed a follow-up may submit it, once.
    claimable: std::collections::HashSet<u64>,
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

    /// Check the persisted queue without installing it in a live session.
    pub(crate) fn saved_work(payload: Option<&[u8]>) -> serde_json::Result<bool> {
        let entries = Self::decode(payload)?;
        Ok(entries.question.is_some()
            || !entries.messages.is_empty()
            || !entries.handoffs.is_empty()
            || !entries.replacements.is_empty())
    }

    fn decode(payload: Option<&[u8]>) -> serde_json::Result<Entries> {
        Ok(payload
            .map(serde_json::from_slice)
            .transpose()?
            .unwrap_or_default())
    }

    #[cfg(test)]
    pub(crate) fn restore(&self, path: &Path, id: SessionId) -> io::Result<()> {
        let store = SessionStore::open(path).map_err(io::Error::other)?;
        self.restore_with_store(SharedSessionStore::new(store), id)
    }

    pub(crate) fn restore_with_store(
        &self,
        store: SharedSessionStore,
        id: SessionId,
    ) -> io::Result<()> {
        let prior = store.lock()?.pending_input(&id).map_err(io::Error::other)?;
        let entries = Self::decode(prior.as_deref())?;
        *self.lock() = State {
            interactive: false,
            changed: tokio::sync::watch::channel(()).0,
            paused: !entries.messages.is_empty() || !entries.handoffs.is_empty(),
            entries,
            claimable: Default::default(),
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
                "{ANSWER_PREFIX}{}: {}",
                id.0,
                serde_json::to_string(&answer)?
            ),
            images: Vec::new(),
        });
        state.save(entries)
    }

    pub fn is_paused(&self) -> bool {
        self.lock().paused
    }

    pub fn snapshot(&self) -> (bool, Vec<PendingMessage>) {
        self.snapshot_with(|| ()).1
    }

    pub(crate) fn snapshot_with<T>(
        &self,
        read: impl FnOnce() -> T,
    ) -> (T, (bool, Vec<PendingMessage>)) {
        let state = self.lock();
        (read(), (state.paused, state.entries.messages.clone()))
    }

    /// Delivery not confirmed; inspect history before deciding whether to resubmit.
    pub fn unconfirmed(&self) -> Vec<PendingMessage> {
        self.lock().entries.handoffs.clone()
    }

    pub fn forget_unconfirmed(&self, id: u64) -> io::Result<bool> {
        let mut state = self.lock();
        if !state.entries.handoffs.iter().any(|item| item.id == id) {
            return Ok(false);
        }
        state.acknowledge(&[id])?;
        Ok(true)
    }

    pub(crate) fn begin_submission(&self, id: u64) -> io::Result<PendingMessage> {
        let mut state = self.lock();
        if state.claimable.remove(&id)
            && let Some(item) = state.entries.handoffs.iter().find(|item| item.id == id)
        {
            return Ok(item.clone());
        }
        Err(io::Error::other(
            "Input handoff is no longer available. Inspect /queue.",
        ))
    }

    pub(crate) fn replacement_guidance(&self, id: u64) -> Vec<PendingMessage> {
        let state = self.lock();
        state
            .entries
            .replacements
            .get(&id)
            .into_iter()
            .flatten()
            .filter_map(|id| {
                state
                    .entries
                    .handoffs
                    .iter()
                    .find(|item| item.id == *id)
                    .cloned()
            })
            .collect()
    }

    pub(crate) fn acknowledge(&self, ids: &[u64]) -> io::Result<()> {
        self.lock().acknowledge(ids)
    }

    /// Release only upon a definite rejection, retaining the original ID and order.
    pub fn release(&self, id: u64) -> io::Result<()> {
        let mut state = self.lock();
        let mut entries = state.entries.clone();
        if entries.handoffs.iter().any(|item| item.id == id) {
            let companions = entries.replacements.remove(&id).unwrap_or_default();
            entries.messages.extend(
                entries
                    .handoffs
                    .extract_if(.., |item| item.id == id || companions.contains(&item.id)),
            );
            entries.messages.sort_by_key(|item| item.id);
            state.save(entries)?;
        }
        state.claimable.remove(&id);
        // Do not attempt the same rejected input repeatedly.
        state.paused = true;
        state.changed.send_replace(());
        Ok(())
    }

    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<()> {
        self.lock().changed.subscribe()
    }

    pub(crate) async fn wait_for_guidance(&self) {
        loop {
            let mut changes = self.subscribe();
            loop {
                {
                    let state = self.lock();
                    if !state.paused
                        && state
                            .entries
                            .messages
                            .iter()
                            .any(|m| m.kind == InputKind::Steer)
                    {
                        return;
                    }
                }
                if changes.changed().await.is_err() {
                    break;
                }
            }
        }
    }

    pub fn pause(&self, paused: bool) {
        let mut state = self.lock();
        state.paused = paused;
        state.changed.send_replace(());
    }

    pub fn push(&self, kind: InputKind, text: String) -> io::Result<u64> {
        self.push_with_images(kind, text, Vec::new())
    }

    /// Attach project image references to guidance or a follow-up. Text may be empty.
    pub fn push_with_images(
        &self,
        kind: InputKind,
        text: String,
        images: Vec<ImageRef>,
    ) -> io::Result<u64> {
        let mut state = self.lock();
        let mut entries = state.entries.clone();
        entries.next += 1;
        let id = entries.next;
        entries.messages.push(PendingMessage {
            id,
            kind,
            text,
            images,
        });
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
    pub fn redirect(&self, text: String) -> io::Result<PendingMessage> {
        let mut state = self.lock();
        let mut entries = state.entries.clone();
        entries.next += 1;
        let urgent = PendingMessage {
            id: entries.next,
            kind: InputKind::Steer,
            text,
            images: Vec::new(),
        };
        let mut batch: Vec<_> = if state.paused {
            Vec::new()
        } else {
            entries
                .messages
                .extract_if(.., |item| item.kind == InputKind::Steer)
                .collect()
        };
        batch.push(urgent);
        let first = batch[0].clone();
        if batch.len() > 1 {
            entries
                .replacements
                .insert(first.id, batch[1..].iter().map(|item| item.id).collect());
        }
        entries.handoffs.extend(batch);
        state.save(entries)?;
        state.claimable.insert(first.id);
        Ok(first)
    }

    /// Late guidance has priority over independent follow-ups. A paused
    /// queue never implicitly supplies a question or permission answer.
    pub fn take_next(&self) -> io::Result<Option<PendingMessage>> {
        let mut state = self.lock();
        if state.paused {
            return Ok(None);
        }
        let index = state
            .entries
            .messages
            .iter()
            .position(|item| item.kind == InputKind::Steer)
            .or_else(|| (!state.entries.messages.is_empty()).then_some(0));
        let Some(index) = index else { return Ok(None) };
        let mut entries = state.entries.clone();
        let item = entries.messages.remove(index);
        entries.handoffs.push(item.clone());
        state.save(entries)?;
        state.claimable.insert(item.id);
        Ok(Some(item))
    }

    #[cfg(test)]
    pub(crate) fn guidance(&self) -> io::Result<Vec<PendingMessage>> {
        self.lock().guidance()
    }

    /// Keep queue readers out until the admitted transcript is published.
    /// A failed checkpoint still leaves a durable, unconfirmed handoff.
    pub(crate) fn admit_guidance<T, E: From<io::Error>>(
        &self,
        prepare: impl FnOnce(&[PendingMessage]) -> Result<T, E>,
        publish: impl FnOnce(T),
    ) -> Result<Vec<PendingMessage>, E> {
        let mut state = self.lock();
        let guidance = state.guidance()?;
        if !guidance.is_empty() {
            let transcript = prepare(&guidance)?;
            state.acknowledge(&guidance.iter().map(|item| item.id).collect::<Vec<_>>())?;
            publish(transcript);
        }
        Ok(guidance)
    }
}

impl State {
    fn guidance(&mut self) -> io::Result<Vec<PendingMessage>> {
        if self.paused
            || !self
                .entries
                .messages
                .iter()
                .any(|item| item.kind == InputKind::Steer)
        {
            return Ok(vec![]);
        }
        let mut entries = self.entries.clone();
        let guidance: Vec<_> = entries
            .messages
            .extract_if(.., |item| item.kind == InputKind::Steer)
            .collect();
        entries.handoffs.extend(guidance.iter().cloned());
        self.save(entries)?;
        Ok(guidance)
    }

    fn acknowledge(&mut self, ids: &[u64]) -> io::Result<()> {
        let mut entries = self.entries.clone();
        entries.handoffs.retain(|item| !ids.contains(&item.id));
        entries.replacements.retain(|id, companions| {
            companions.retain(|item| !ids.contains(item));
            !ids.contains(id) && !companions.is_empty()
        });
        self.save(entries)?;
        self.claimable.retain(|id| !ids.contains(id));
        Ok(())
    }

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
                .lock()?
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

    #[tokio::test]
    async fn deferred_answer_and_withdraw_are_exclusive_across_restarts()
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
        let wake = queue.wait_for_guidance();
        tokio::pin!(wake);
        assert!(futures_util::poll!(&mut wake).is_pending());
        queue.answer(id, "1")?;
        assert!(futures_util::poll!(&mut wake).is_ready());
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
        let reply = PendingMessage::deferred_answer(&replies[0].text).unwrap();
        assert_eq!(reply.question_id, id);
        assert_eq!(
            reply.answer,
            agentor_protocol::QuestionAnswer::Selected(vec!["json".into()])
        );
        assert!(PendingMessage::deferred_answer(&format!("{} edited", replies[0].text)).is_none());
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
    fn admit_guidance_publishes_after_acknowledgement_and_skips_empty_batches()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sessions.db");
        let key = SessionStore::open(&path)?
            .register_session("project", None)?
            .id;
        let queue = PendingInput::default();
        queue.restore(&path, key.clone())?;
        let id = queue.push(InputKind::Steer, "change".into())?;
        let mut published = None;

        let admitted = queue.admit_guidance(
            |batch| Ok::<_, io::Error>(batch[0].text.clone()),
            |text| {
                // Inspect the persisted state without reentering the locked queue.
                let reopened = PendingInput::default();
                reopened.restore(&path, key).unwrap();
                assert!(reopened.unconfirmed().is_empty());
                published = Some(text);
            },
        )?;
        assert_eq!(admitted.len(), 1);
        assert_eq!(admitted[0].id, id);
        assert_eq!(published.as_deref(), Some("change"));

        let changes = queue.subscribe();
        let empty = queue.admit_guidance::<(), io::Error>(
            |_| panic!("empty guidance must not be prepared"),
            |_| panic!("empty guidance must not be published"),
        )?;
        assert!(empty.is_empty());
        assert!(!changes.has_changed()?);
        Ok(())
    }

    #[test]
    fn urgent_redirect_preserves_order_and_respects_pause() -> io::Result<()> {
        let queue = PendingInput::default();
        queue.push(InputKind::Next, "later".into())?;
        queue.push(InputKind::Steer, "first".into())?;
        queue.push(InputKind::Steer, "second".into())?;
        let first = queue.redirect("now".into())?;
        assert_eq!(first.text, "first");
        assert!(
            queue.guidance()?.is_empty(),
            "the old turn cannot claim the replacement batch"
        );
        assert_eq!(queue.begin_submission(first.id)?.text, "first");
        assert_eq!(
            queue
                .replacement_guidance(first.id)
                .into_iter()
                .map(|item| item.text)
                .collect::<Vec<_>>(),
            ["second", "now"]
        );
        queue.pause(true);
        assert_eq!(queue.redirect("urgent".into())?.text, "urgent");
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
        assert_eq!(reopened.unconfirmed()[0].text, "more");
        assert!(
            reopened
                .begin_submission(reopened.unconfirmed()[0].id)
                .is_err()
        );
        reopened.pause(false);
        let item = reopened.take_next()?.unwrap();
        assert_eq!(item.text, "later");
        assert_eq!(reopened.begin_submission(item.id)?.text, "later");
        assert!(reopened.begin_submission(item.id).is_err());
        reopened.release(item.id)?;
        assert!(reopened.snapshot().0);
        assert_eq!(reopened.snapshot().1[0].id, item.id);
        reopened.pause(false);
        assert_eq!(reopened.take_next()?.unwrap().id, item.id);
        reopened.acknowledge(&[item.id])?;
        assert!(reopened.take_next()?.is_none());
        assert_eq!(reopened.unconfirmed().len(), 1);
        assert!(store.pending_input(&other)?.is_none());
        Ok(())
    }
}
