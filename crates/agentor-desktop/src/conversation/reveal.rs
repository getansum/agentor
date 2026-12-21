//! Pace only the uncommitted answer. The authoritative snapshot is never truncated.
use super::{Conversation, SessionSnapshot};
use agentor_protocol::SessionPhase;
use gpui::{Context, Timer};
use std::time::Duration;

#[derive(Default)]
pub(super) struct Reveal {
    shown: usize,
    scheduled: bool,
}

impl Reveal {
    pub(super) fn receive(
        &mut self,
        old: Option<&SessionSnapshot>,
        new: Option<&SessionSnapshot>,
        switched: bool,
    ) {
        let Some(next) = new else {
            self.shown = 0;
            return;
        };
        let text = &next.partial_answer;
        if switched
            || next.phase != SessionPhase::Running
            || next.active_tool.is_some()
            || old.is_none_or(|prev| {
                !text.starts_with(&prev.partial_answer)
                    || prev.messages.len() != next.messages.len() && !prev.partial_answer.is_empty()
            })
        {
            self.shown = text.len();
        } else if !self.scheduled {
            self.advance(text);
        }
    }

    // One word per tick normally; drain even a large burst in at most 10 ticks.
    fn advance(&mut self, text: &str) {
        let tail = &text[self.shown..];
        let mut words = tail.split_inclusive(char::is_whitespace);
        let count = words.clone().count();
        self.shown += words
            .by_ref()
            .take(count.saturating_sub(9).max(1))
            .map(str::len)
            .sum::<usize>();
    }

    pub(super) fn visible(&self, mut snapshot: Option<SessionSnapshot>) -> Option<SessionSnapshot> {
        if let Some(s) = &mut snapshot {
            s.partial_answer.truncate(self.shown);
        }
        snapshot
    }
}

impl Conversation {
    pub(super) fn schedule_reveal(&mut self, cx: &mut Context<Self>) {
        if self.reveal.scheduled
            || self
                .history
                .as_ref()
                .is_none_or(|s| s.partial_answer.len() <= self.reveal.shown)
        {
            return;
        }
        self.reveal.scheduled = true;
        cx.spawn(async move |view, cx| {
            Timer::after(Duration::from_millis(32)).await;
            let _ = view.update(cx, |this, cx| {
                this.reveal.scheduled = false;
                let Some(snapshot) = &this.history else {
                    return;
                };
                if this.reveal.shown < snapshot.partial_answer.len() {
                    this.reveal.advance(&snapshot.partial_answer);
                    this.sync_rows(this.vm.session, false, false, None, cx);
                    this.schedule_reveal(cx);
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bursts_are_bounded_and_utf8_safe() {
        let mut reveal = Reveal::default();
        let text = "Ещё один пример 🦀";
        reveal.advance(text);
        assert_eq!(&text[..reveal.shown], "Ещё ");
        let text = text.repeat(200);
        for _ in 0..10 {
            reveal.advance(&text);
        }
        assert_eq!(reveal.shown, text.len());
    }
}
