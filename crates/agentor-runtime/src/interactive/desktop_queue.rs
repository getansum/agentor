//! Durable FIFO for Desktop turns that cannot be steered into a running request.
//! These entries are separate from CLI input and are never submitted on open.

use std::collections::VecDeque;

use agentor_protocol::{Payload, QueuePayload, QueueSaved, ReasoningEffort, SessionCommand};

use super::*;
use crate::session_store::{FOLLOW_UPS_STATE, SessionTape, TapeError};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnChoices {
    #[serde(with = "Mode")]
    pub mode: PermissionMode,
    pub model: String,
    /// Why `model` was selected; unknown for an entry queued before the
    /// reason was recorded.
    #[serde(default)]
    pub model_source: ModelSource,
    pub profile: Option<String>,
    pub effort: Option<ReasoningEffort>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopFollowUp {
    pub id: u64,
    pub request: SessionCommand,
    pub choices: TurnChoices,
    mode_tag: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Queue {
    next: u64,
    waiting: VecDeque<DesktopFollowUp>,
}

struct SavedQueue {
    /// The session the queued modes are authenticated for.
    id: String,
    tape: SessionTape,
    seen: Option<Seq>,
    queue: Queue,
}

impl SavedQueue {
    /// Saves the queue unless another client changed it since it was read.
    fn write(self) -> Result<()> {
        let payload = Payload::Queue(QueuePayload::FollowUpsSaved(QueueSaved {
            state: serde_json::to_value(&self.queue)?,
        }));
        self.tape
            .replace_state(FOLLOW_UPS_STATE, self.seen, &payload)
            .map_err(|error| match error {
                TapeError::StaleState(_) => {
                    "The Desktop queue changed in another client; try again".into()
                }
                error => Box::<dyn Error>::from(error),
            })?;
        Ok(())
    }
}

fn validate_command(request: &SessionCommand) -> Result<()> {
    match request {
        SessionCommand::Send(text) if !text.trim().is_empty() => Ok(()),
        SessionCommand::SendImages { text, images }
            if !text.trim().is_empty() || !images.is_empty() =>
        {
            Ok(())
        }
        SessionCommand::UseSkill { .. } => Ok(()),
        _ => Err("Expected a message or skill command".into()),
    }
}

impl InteractiveSessions {
    /// The queue of an open conversation, on its tape, with the version read.
    fn read_desktop_queue(&self, number: i64) -> Result<SavedQueue> {
        let (view, _) = self.open.get(&number).ok_or(crate::RuntimeError::Closed)?;
        let id = view
            .session
            .state()
            .session_id
            .ok_or(crate::RuntimeError::Closed)?;
        let tape = view
            .session
            .owner_tape()
            .ok_or(crate::RuntimeError::Closed)?;
        let (seen, queue) = match tape.saved_value_at(FOLLOW_UPS_STATE)? {
            Some((seen, value)) => (Some(seen), serde_json::from_value(value)?),
            None => (None, Queue::default()),
        };
        Ok(SavedQueue {
            id,
            tape,
            seen,
            queue,
        })
    }

    fn follow_up_tag(
        &self,
        id: &str,
        entry: &DesktopFollowUp,
        create: bool,
    ) -> Result<Option<String>> {
        let Some(key) = self.catalog.mode_key.as_ref() else {
            return Ok(None);
        };
        if entry.choices.mode == PermissionMode::ReadOnly {
            return Ok(None);
        }
        // Authenticate the queued command as well as its settings. A checkout
        // must not be able to attach a saved elevated mode to a different prompt.
        let payload = serde_json::to_string(&(
            "desktop-follow-up-v1",
            entry.id,
            &entry.request,
            &entry.choices,
        ))?;
        key.tag(id, &payload, create)
    }

    fn check_follow_up_mode(&self, id: &str, entry: &DesktopFollowUp) -> Result<()> {
        if self.catalog.mode_key.is_some() && entry.choices.mode != PermissionMode::ReadOnly {
            let expected = self.follow_up_tag(id, entry, false)?;
            if expected.is_none() || expected != entry.mode_tag {
                return Err("The queued permission mode could not be verified; remove and resend the message".into());
            }
        }
        Ok(())
    }

    pub fn desktop_follow_ups(&self, number: i64) -> Result<VecDeque<DesktopFollowUp>> {
        Ok(self.read_desktop_queue(number)?.queue.waiting)
    }

    pub fn queue_desktop_follow_up(
        &self,
        number: i64,
        request: SessionCommand,
        choices: TurnChoices,
    ) -> Result<u64> {
        validate_command(&request)?;
        let mut saved = self.read_desktop_queue(number)?;
        let next = saved
            .queue
            .next
            .checked_add(1)
            .ok_or("Desktop queue ID exhausted")?;
        saved.queue.next = next;
        let mut entry = DesktopFollowUp {
            id: next,
            request,
            choices,
            mode_tag: None,
        };
        entry.mode_tag = self.follow_up_tag(&saved.id, &entry, true)?;
        saved.queue.waiting.push_back(entry);
        saved.write()?;
        Ok(next)
    }

    pub fn change_desktop_follow_up(
        &self,
        number: i64,
        sequence: u64,
        text: Option<String>,
    ) -> Result<()> {
        let mut saved = self.read_desktop_queue(number)?;
        let index = saved
            .queue
            .waiting
            .iter()
            .position(|entry| entry.id == sequence)
            .ok_or("Message is no longer queued")?;
        if let Some(text) = text {
            let entry = &mut saved.queue.waiting[index];
            self.check_follow_up_mode(&saved.id, entry)?;
            match &mut entry.request {
                SessionCommand::Send(body) if !text.trim().is_empty() => *body = text,
                SessionCommand::SendImages { text: body, images }
                    if !text.trim().is_empty() || !images.is_empty() =>
                {
                    *body = text
                }
                _ => return Err("Expected nonempty message text, or an image attachment".into()),
            }
            entry.mode_tag = self.follow_up_tag(&saved.id, entry, true)?;
        } else {
            saved.queue.waiting.remove(index);
        }
        saved.write()
    }

    /// Inspect and validate the head before any model reconfiguration or claim.
    pub fn next_desktop_follow_up(&self, number: i64) -> Result<Option<DesktopFollowUp>> {
        let mut saved = self.read_desktop_queue(number)?;
        let Some(entry) = saved.queue.waiting.pop_front() else {
            return Ok(None);
        };
        validate_command(&entry.request)?;
        self.check_follow_up_mode(&saved.id, &entry)?;
        self.resolve_turn_model(
            Some(&entry.choices.model),
            entry.choices.profile.as_deref(),
            None,
        )?;
        if entry.choices.effort.is_some_and(|effort| {
            !self
                .reasoning_efforts(&entry.choices.model)
                .contains(&effort)
        }) {
            return Err("The queued reasoning effort is no longer supported".into());
        }
        Ok(Some(entry))
    }

    /// Claim exactly the head that was prepared, before submitting to the runtime.
    /// A crash after claim has unknown delivery; never replay the claimed row.
    pub fn claim_desktop_follow_up(&self, number: i64, entry: &DesktopFollowUp) -> Result<()> {
        let mut saved = self.read_desktop_queue(number)?;
        if saved.queue.waiting.pop_front().as_ref() != Some(entry) {
            return Err("The Desktop queue changed in another client; try again".into());
        }
        self.check_follow_up_mode(&saved.id, entry)?;
        saved.write()
    }

    /// Only for a definite synchronous rejection, before a turn receipt exists.
    pub fn release_desktop_follow_up(&self, number: i64, entry: DesktopFollowUp) -> Result<()> {
        let mut saved = self.read_desktop_queue(number)?;
        if saved
            .queue
            .waiting
            .front()
            .is_some_and(|head| head.id <= entry.id)
        {
            return Err("The Desktop queue changed during submission; inspect the conversation before resending".into());
        }
        saved.queue.waiting.push_front(entry);
        saved.write()
    }
}
