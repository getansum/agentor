//! What a client holds of a session it follows.

use crate::{SessionState, Timeline, TimelineUpdate, Transcript};

/// The transcript and the state of one followed session. Every client folds
/// its subscription into one of these, so all of them show the same.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionView {
    pub transcript: Transcript,
    pub state: SessionState,
}

impl SessionView {
    pub fn apply(&mut self, update: TimelineUpdate) {
        match update {
            TimelineUpdate::Timeline(timeline) => *self = Self::from(*timeline),
            TimelineUpdate::Record(record) => self.transcript.apply(&record),
            TimelineUpdate::State(state) => self.state = *state,
        }
    }
}

impl From<Timeline> for SessionView {
    fn from(timeline: Timeline) -> Self {
        Self {
            transcript: Transcript::opened(&timeline.records, timeline.state.opened_at),
            state: timeline.state,
        }
    }
}
