//! Unread background turns live in the snapshot so coalesced updates cannot lose them.
use crate::contracts::Entry;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Finished,
    Failed,
    Question,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Banner {
    pub number: i64,
    pub outcome: Outcome,
    pub remaining: usize,
}

#[derive(Clone, Default)]
pub struct Inbox(Vec<(i64, Outcome)>);

impl Inbox {
    pub fn finished(&mut self, number: i64, failed: bool) {
        self.0.retain(|(id, _)| *id != number);
        self.0.push((
            number,
            if failed {
                Outcome::Failed
            } else {
                Outcome::Finished
            },
        ));
    }

    /// Opening a session acknowledges its notification. Removed sessions disappear too.
    pub fn sync(&mut self, current: i64, entries: &[Entry]) {
        self.0.retain_mut(|(number, outcome)| {
            let Some(entry) = entries.iter().find(|e| e.number == *number) else {
                return false;
            };
            if entry.waiting && *outcome == Outcome::Finished {
                *outcome = Outcome::Question;
            }
            *number != current && !entry.busy
        });
    }

    pub fn banner(&self) -> Option<Banner> {
        let &(number, outcome) = self.0.first()?;
        Some(Banner {
            number,
            outcome,
            remaining: self.0.len() - 1,
        })
    }
}

#[test]
fn unread_turns_survive_progress_until_opened_or_deleted() {
    let entries = [1, 2, 3].map(|number| Entry {
        number,
        title: String::new(),
        waiting: number == 2,
        busy: false,
    });
    let mut inbox = Inbox::default();
    inbox.finished(1, false);
    inbox.finished(2, false);
    inbox.finished(3, true);
    for _ in 0..2 {
        inbox.sync(1, &entries);
        assert_eq!(
            inbox.banner(),
            Some(Banner {
                number: 2,
                outcome: Outcome::Question,
                remaining: 1
            })
        );
    }
    inbox.sync(2, &entries);
    assert_eq!(
        inbox.banner(),
        Some(Banner {
            number: 3,
            outcome: Outcome::Failed,
            remaining: 0
        })
    );
    inbox.sync(1, &entries[..2]);
    assert_eq!(inbox.banner(), None);
}
