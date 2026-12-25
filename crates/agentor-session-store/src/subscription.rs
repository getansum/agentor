//! Following a conversation: its records in order, then what the open session
//! is doing.

use std::collections::VecDeque;

use agentor_protocol::{Record, RecordSeq, SessionState, Timeline, TimelineUpdate};
use agentor_storage::Seq;
use tokio::sync::watch;

use crate::{SessionTape, TapeError};

/// Follows the records of a tape. A follower that falls behind reads the tape
/// where it stopped: a notification only says that the tape moved.
pub struct TapeFollower {
    tape: SessionTape,
    head: Seq,
    moved: watch::Receiver<Option<Seq>>,
}

impl TapeFollower {
    /// The records after `after` are new to this follower.
    pub fn new(tape: SessionTape, after: Seq) -> Result<Self, TapeError> {
        let moved = tape.watch_head()?;
        Ok(Self {
            tape,
            head: after,
            moved,
        })
    }

    /// Records written since the last call.
    pub fn read(&mut self) -> Result<Vec<Record>, TapeError> {
        self.moved.borrow_and_update();
        let timeline = self.tape.timeline(self.head)?;
        let Some(last) = timeline.records.last() else {
            return Ok(Vec::new());
        };
        // A record of an unknown kind is passed too, not read again.
        let last = last.seq;
        let records = self.tape.wire_records(&timeline.records)?;
        self.head = last;
        Ok(records)
    }

    /// Completes when there may be records to [`Self::read`].
    pub async fn moved(&mut self) {
        // The tape holds the sender: it cannot be gone while this reads it.
        let _ = self.moved.changed().await;
    }
}

/// One client's view of an open session: the timeline first, then every record
/// and state change after it. A state is delivered after the records written
/// before it, so a client never sees an outcome ahead of its cause.
pub struct SessionSubscription {
    follower: TapeFollower,
    state: watch::Receiver<SessionState>,
    /// The state delivered last; `None` before the timeline.
    revision: Option<u64>,
    records: VecDeque<Record>,
    changed: Option<SessionState>,
}

impl SessionSubscription {
    pub fn new(
        tape: SessionTape,
        after: Seq,
        state: watch::Receiver<SessionState>,
    ) -> Result<Self, TapeError> {
        Ok(Self {
            follower: TapeFollower::new(tape, after)?,
            state,
            revision: None,
            records: VecDeque::new(),
            changed: None,
        })
    }

    /// The next update. `None` when the session is closed and everything was
    /// delivered. Dropping the future loses nothing.
    pub async fn recv(&mut self) -> Result<Option<TimelineUpdate>, TapeError> {
        loop {
            if let Some(update) = self.try_recv()? {
                return Ok(Some(update));
            }
            let open = tokio::select! {
                () = self.follower.moved() => true,
                changed = self.state.changed() => changed.is_ok(),
            };
            if !open {
                return self.try_recv();
            }
        }
    }

    /// The next update that is already there.
    pub fn try_recv(&mut self) -> Result<Option<TimelineUpdate>, TapeError> {
        let Some(revision) = self.revision else {
            let state = self.state.borrow_and_update().clone();
            let records = self.follower.read()?;
            self.revision = Some(state.revision);
            return Ok(Some(TimelineUpdate::Timeline(Box::new(Timeline {
                head: RecordSeq(self.follower.head.0),
                records,
                state,
            }))));
        };
        if self.records.is_empty() && self.changed.is_none() {
            // The state is read first: the records it follows are on the tape.
            let state = self.state.borrow_and_update();
            if state.revision != revision {
                self.revision = Some(state.revision);
                self.changed = Some(state.clone());
            }
            drop(state);
            self.records.extend(self.follower.read()?);
        }
        if let Some(record) = self.records.pop_front() {
            return Ok(Some(TimelineUpdate::Record(Box::new(record))));
        }
        Ok(self
            .changed
            .take()
            .map(|state| TimelineUpdate::State(Box::new(state))))
    }
}

#[cfg(test)]
#[path = "subscription_tests.rs"]
mod tests;
