//! Pace only the answer that is being written. The transcript is never truncated.
use super::Conversation;
use agentor_protocol::{RecordSeq, SessionPhase, SessionView, TranscriptEntry, TranscriptItem};
use gpui::{Context, Timer};
use std::time::Duration;

#[derive(Default)]
pub(super) struct Reveal {
    /// The entry being written, and how much of it is shown.
    entry: Option<RecordSeq>,
    shown: usize,
    scheduled: bool,
}

fn text(entry: &TranscriptEntry) -> &str {
    match &entry.item {
        TranscriptItem::Agent { text, .. } => text,
        _ => "",
    }
}

impl Reveal {
    pub(super) fn receive(&mut self, view: Option<&SessionView>, switched: bool) {
        let Some((entry, view)) = view.and_then(|view| Some((view.transcript.streaming()?, view)))
        else {
            *self = Self {
                scheduled: self.scheduled,
                ..Self::default()
            };
            return;
        };
        let text = text(entry);
        if self.entry != Some(entry.seq) {
            self.entry = Some(entry.seq);
            self.shown = 0;
        }
        if switched || view.state.phase != SessionPhase::Running || view.state.active_tool.is_some()
        {
            self.shown = text.len();
        } else if !self.scheduled {
            self.advance(text);
        }
    }

    /// The part of the text of `entry` to show.
    pub(super) fn visible<'a>(&self, entry: RecordSeq, text: &'a str) -> &'a str {
        if self.entry == Some(entry) {
            &text[..self.shown.min(text.len())]
        } else {
            text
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
}

impl Conversation {
    pub(super) fn schedule_reveal(&mut self, cx: &mut Context<Self>) {
        let pending = |this: &Self| {
            let entry = this.history.as_ref()?.transcript.streaming()?;
            (this.reveal.shown < text(entry).len()).then(|| text(entry).to_owned())
        };
        if self.reveal.scheduled || pending(self).is_none() {
            return;
        }
        self.reveal.scheduled = true;
        cx.spawn(async move |view, cx| {
            Timer::after(Duration::from_millis(32)).await;
            let _ = view.update(cx, |this, cx| {
                this.reveal.scheduled = false;
                if let Some(text) = pending(this) {
                    this.reveal.advance(&text);
                    this.sync_rows(this.vm.session, false, false, false, cx);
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
