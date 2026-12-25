//! A switched-away conversation keeps its worker. Only the selected view paints progress.
use super::{activity::Notices, foreground_turn::Live};
use agentor_protocol::{CommandResult, FinishReason, SessionInstanceId};
use agentor_runtime::{RuntimeError, SessionHandle};
use std::{collections::HashMap, io};
use tokio::{sync::oneshot, task::JoinHandle};

struct Parked {
    resume: oneshot::Sender<()>,
    worker: JoinHandle<Option<Live>>,
}

#[derive(Default)]
pub(super) struct Conversations(HashMap<u64, Parked>);

impl Conversations {
    pub fn park(
        &mut self,
        session: SessionHandle,
        number: i64,
        mut live: Live,
        notices: Notices,
        settings_pending: bool,
    ) {
        let instance = session.instance_id();
        let (resume, mut selected) = oneshot::channel();
        let worker = tokio::spawn(async move {
            let mut permissions = session.permissions().subscribe();
            let mut initial = Some(permissions.snapshot());
            let label = format!("Session #{number}");
            loop {
                tokio::select! {
                    biased;
                    selection = &mut selected => {
                        if selection.is_ok() { return Some(live); }
                        live.receipt.cancel();
                        return None;
                    }
                    result = live.receipt.wait_mut() => match advance(&session, result, settings_pending) {
                        Ok(next) => live = next,
                        Err(state) => {
                            notices.push(format!("{label} · {state} · /resume {number}"));
                            return None;
                        }
                    },
                    Some(requests) = async {
                        if let Some(list) = initial.take() { Some(list) } else { permissions.changed().await }
                    } => {
                        if requests.iter().any(|r| r.owner == Some((instance,live.receipt.id()))) {
                            notices.push(format!("{label} · permission requested · /resume {number}"));
                        }
                    }
                    update = live.timeline.recv() => match update {
                        Ok(Some(update)) => live.progress.observe(update),
                        Ok(None) => {
                            notices.push(format!("{label} · closed"));
                            return None;
                        }
                        Err(error) => {
                            live.receipt.cancel();
                            notices.push(format!("{label} · {error} · /resume {number}"));
                            return None;
                        }
                    },
                }
            }
        });
        self.0.insert(instance.0, Parked { resume, worker });
    }

    pub async fn resume(&mut self, instance: SessionInstanceId) -> io::Result<Option<Live>> {
        let Some(parked) = self.0.remove(&instance.0) else {
            return Ok(None);
        };
        let _ = parked.resume.send(());
        parked.worker.await.map_err(io::Error::other)
    }
}

/// Keep following queued tasks until the owner needs attention or has nothing left.
fn advance(
    session: &SessionHandle,
    result: Result<CommandResult, RuntimeError>,
    settings_pending: bool,
) -> Result<Live, String> {
    let queue = session.pending_input();
    match result {
        Ok(CommandResult::Completed {
            finish_reason: FinishReason::Stop,
            ..
        }) => (),
        Ok(CommandResult::WaitingForAnswer(q)) => {
            return Err(format!("question · {} · /question", q.text));
        }
        other => {
            if !queue.snapshot().1.is_empty() {
                queue.pause(true);
            }
            return Err(other.map_or_else(|e| e.to_string(), |_| "stopped".into()));
        }
    }
    if settings_pending {
        return Err("finished · resume to apply pending changes".into());
    }
    let Some(item) = queue.take_next().map_err(|e| e.to_string())? else {
        return Err("finished".into());
    };
    Live::start_pending(session, item.id).map_err(|error| error.to_string())
}
