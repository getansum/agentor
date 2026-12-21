//! Durable FIFO for Desktop turns that cannot be steered into a running request.
//! These entries are separate from CLI input and are never submitted on open.

use std::collections::VecDeque;

use agentor_protocol::{ReasoningEffort, SessionCommand};

use super::*;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnChoices {
    #[serde(with = "Mode")]
    pub mode: PermissionMode,
    pub model: String,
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
    pub fn init_desktop_queue(&self) -> Result<()> {
        Ok(self.catalog.store.init_desktop_queue()?)
    }

    fn desktop_queue_id(&self, number: i64) -> Result<SessionId> {
        let (view, _) = self.open.get(&number).ok_or(crate::RuntimeError::Closed)?;
        let id = view
            .session
            .snapshot()
            .session_id
            .ok_or(crate::RuntimeError::Closed)?;
        Ok(SessionId::new(id)?)
    }

    fn read_desktop_queue(&self, id: &SessionId) -> Result<(Option<Vec<u8>>, Queue)> {
        let prior = self.catalog.store.desktop_queue(id)?;
        let queue = prior
            .as_deref()
            .map(serde_json::from_slice)
            .transpose()?
            .unwrap_or_default();
        Ok((prior, queue))
    }

    fn write_desktop_queue(
        &self,
        id: &SessionId,
        prior: Option<&[u8]>,
        queue: &Queue,
    ) -> Result<()> {
        if !self
            .catalog
            .store
            .replace_desktop_queue(id, prior, &serde_json::to_vec(queue)?)?
        {
            return Err("The Desktop queue changed in another client; try again".into());
        }
        Ok(())
    }

    fn follow_up_tag(
        &self,
        id: &SessionId,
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
        key.tag(id.as_str(), &payload, create)
    }

    fn check_follow_up_mode(&self, id: &SessionId, entry: &DesktopFollowUp) -> Result<()> {
        if self.catalog.mode_key.is_some() && entry.choices.mode != PermissionMode::ReadOnly {
            let expected = self.follow_up_tag(id, entry, false)?;
            if expected.is_none() || expected != entry.mode_tag {
                return Err("The queued permission mode could not be verified; remove and resend the message".into());
            }
        }
        Ok(())
    }

    pub fn desktop_follow_ups(&self, number: i64) -> Result<VecDeque<DesktopFollowUp>> {
        Ok(self
            .read_desktop_queue(&self.desktop_queue_id(number)?)?
            .1
            .waiting)
    }

    pub fn queue_desktop_follow_up(
        &self,
        number: i64,
        request: SessionCommand,
        choices: TurnChoices,
    ) -> Result<u64> {
        validate_command(&request)?;
        let id = self.desktop_queue_id(number)?;
        let (prior, mut queue) = self.read_desktop_queue(&id)?;
        queue.next = queue
            .next
            .checked_add(1)
            .ok_or("Desktop queue ID exhausted")?;
        let mut entry = DesktopFollowUp {
            id: queue.next,
            request,
            choices,
            mode_tag: None,
        };
        entry.mode_tag = self.follow_up_tag(&id, &entry, true)?;
        queue.waiting.push_back(entry);
        self.write_desktop_queue(&id, prior.as_deref(), &queue)?;
        Ok(queue.next)
    }

    pub fn change_desktop_follow_up(
        &self,
        number: i64,
        sequence: u64,
        text: Option<String>,
    ) -> Result<()> {
        let id = self.desktop_queue_id(number)?;
        let (prior, mut queue) = self.read_desktop_queue(&id)?;
        let index = queue
            .waiting
            .iter()
            .position(|entry| entry.id == sequence)
            .ok_or("Message is no longer queued")?;
        if let Some(text) = text {
            let entry = &mut queue.waiting[index];
            self.check_follow_up_mode(&id, entry)?;
            match &mut entry.request {
                SessionCommand::Send(body) if !text.trim().is_empty() => *body = text,
                SessionCommand::SendImages { text: body, images }
                    if !text.trim().is_empty() || !images.is_empty() =>
                {
                    *body = text
                }
                _ => return Err("Expected nonempty message text, or an image attachment".into()),
            }
            entry.mode_tag = self.follow_up_tag(&id, entry, true)?;
        } else {
            queue.waiting.remove(index);
        }
        self.write_desktop_queue(&id, prior.as_deref(), &queue)
    }

    /// Inspect and validate the head before any model reconfiguration or claim.
    pub fn next_desktop_follow_up(&self, number: i64) -> Result<Option<DesktopFollowUp>> {
        let id = self.desktop_queue_id(number)?;
        let (_, mut queue) = self.read_desktop_queue(&id)?;
        let Some(entry) = queue.waiting.pop_front() else {
            return Ok(None);
        };
        validate_command(&entry.request)?;
        self.check_follow_up_mode(&id, &entry)?;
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
        let id = self.desktop_queue_id(number)?;
        let (prior, mut queue) = self.read_desktop_queue(&id)?;
        if queue.waiting.pop_front().as_ref() != Some(entry) {
            return Err("The Desktop queue changed in another client; try again".into());
        }
        self.check_follow_up_mode(&id, entry)?;
        self.write_desktop_queue(&id, prior.as_deref(), &queue)
    }

    /// Only for a definite synchronous rejection, before a turn receipt exists.
    pub fn release_desktop_follow_up(&self, number: i64, entry: DesktopFollowUp) -> Result<()> {
        let id = self.desktop_queue_id(number)?;
        let (prior, mut queue) = self.read_desktop_queue(&id)?;
        if queue
            .waiting
            .front()
            .is_some_and(|head| head.id <= entry.id)
        {
            return Err("The Desktop queue changed during submission; inspect the conversation before resending".into());
        }
        queue.waiting.push_front(entry);
        self.write_desktop_queue(&id, prior.as_deref(), &queue)
    }
}
