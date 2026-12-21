//! Unread background turns live in the snapshot so coalesced updates cannot lose them.
use crate::contracts::Entry;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Finished,
    Failed,
    Question,
    WorkerQuestion,
    WorkerPermission,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Banner {
    pub number: i64,
    pub outcome: Outcome,
    pub remaining: usize,
}

/// A prompt belongs to a specific worker run, not just a reusable tab name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attention {
    pub owner: i64,
    pub agent: String,
    pub instance: u64,
    pub request: u64,
    pub permission: bool,
    pub text: String,
}

#[derive(Clone, Default)]
pub struct Inbox(Vec<(i64, Outcome)>, Vec<Attention>);

impl Inbox {
    pub fn finished(&mut self, number: i64, failed: bool) {
        if self.1.iter().any(|r| r.owner == number) {
            return;
        }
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

    pub fn dismiss(&mut self, number: i64) {
        self.0.retain(|(id, _)| *id != number);
    }

    pub fn worker(&self, number: i64, outcome: Outcome) -> Option<&Attention> {
        self.1.iter().find(|r| {
            r.owner == number
                && matches!(
                    (r.permission, outcome),
                    (true, Outcome::WorkerPermission) | (false, Outcome::WorkerQuestion)
                )
        })
    }

    /// Only new request identities raise banners. A dismissed request stays
    /// visible in the transcript and sidebar until the worker clears it.
    pub fn workers(&mut self, requests: &[Attention]) {
        self.0.retain(|(id, outcome)| {
            !matches!(outcome, Outcome::WorkerQuestion | Outcome::WorkerPermission)
                || requests.iter().any(|r| r.owner == *id)
        });
        for request in requests.iter().rev() {
            if !self.1.contains(request) {
                self.dismiss(request.owner);
                self.0.insert(
                    0,
                    (
                        request.owner,
                        if request.permission {
                            Outcome::WorkerPermission
                        } else {
                            Outcome::WorkerQuestion
                        },
                    ),
                );
            }
        }
        requests.clone_into(&mut self.1);
        for (id, outcome) in &mut self.0 {
            if matches!(outcome, Outcome::WorkerPermission | Outcome::WorkerQuestion)
                && let Some(first) = requests.iter().find(|r| r.owner == *id)
            {
                *outcome = if first.permission {
                    Outcome::WorkerPermission
                } else {
                    Outcome::WorkerQuestion
                };
            }
        }
    }

    /// Opening a session acknowledges its notification. Removed sessions disappear too.
    pub fn sync(&mut self, current: i64, entries: &[Entry]) {
        self.0.retain_mut(|(number, outcome)| {
            let Some(entry) = entries.iter().find(|e| e.number == *number) else {
                return false;
            };
            if matches!(outcome, Outcome::WorkerQuestion | Outcome::WorkerPermission) {
                return entry.waiting;
            }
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
fn dismiss_advances_inbox_without_suppressing_future_notifications() {
    let mut inbox = Inbox::default();
    inbox.finished(2, false);
    inbox.finished(3, false);
    inbox.dismiss(2);
    inbox.dismiss(2);
    assert_eq!(inbox.banner().unwrap().number, 3);
    inbox.finished(2, true);
    inbox.dismiss(3);
    assert_eq!(inbox.banner().unwrap().outcome, Outcome::Failed);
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
