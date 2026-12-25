//! Live operation ownership is independent of the session writer. Recorded
//! attempts, not these process-local IDs, establish effects after a restart.
use agentor_session_store::AttemptNumber;
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use agentor_model::ToolCall;
use tokio::{sync::watch, time::Instant};

use crate::command::watchdog::Output;

/// An observation interval, never an execution deadline. A silent command may
/// still be doing useful work. Space subsequent reviews further apart.
const QUIET: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperationState {
    Running,
    Waiting(Vec<String>),
    Quiet,
}

/// Does not include command lines, arguments, file contents or model output.
#[derive(Debug, Clone)]
pub struct OperationSnapshot {
    pub id: u64,
    pub owner: Option<String>,
    pub name: String,
    pub elapsed: Duration,
    pub since_activity: Duration,
    pub state: OperationState,
    pub attempt: Option<AttemptNumber>,
}

#[derive(Default, Clone)]
pub struct Supervisor(Arc<Registry>);

#[derive(Default)]
struct Registry {
    live: Mutex<BTreeMap<u64, Entry>>,
    changed: watch::Sender<()>,
}

struct Entry {
    name: String,
    started: Instant,
    activity: Instant,
    waiting: Option<Vec<String>>,
    attempt: Option<AttemptNumber>,
    next_review: Instant,
    interval: Duration,
    output: Option<Output>,
    tool_call: Option<String>,
}

impl Registry {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<u64, Entry>> {
        self.live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Entry {
    fn age(&self) -> Duration {
        self.output
            .as_ref()
            .map_or_else(|| self.activity.elapsed(), |o| o.age())
    }
}

/// A unique guard, removed on success, error, panic or cancellation.
pub struct Operation {
    registry: Supervisor,
    id: u64,
}

impl Supervisor {
    pub fn tool_output(&self) -> Vec<(String, [String; 2])> {
        self.0
            .lock()
            .values()
            .filter_map(|entry| {
                let id = entry.tool_call.clone()?;
                let output = entry.output.as_ref()?.summary(true);
                Some((
                    id,
                    ["stdout_tail", "stderr_tail"]
                        .map(|key| output[key].as_str().unwrap_or_default().to_owned()),
                ))
            })
            .collect()
    }
    pub fn progress(&self) -> serde_json::Value {
        let live = self.0.lock();
        serde_json::Value::Array(live.iter().map(|(id,e)| serde_json::json!({
            "operation_id":id,"operation":e.name,"elapsed_s":e.started.elapsed().as_secs(),
            "activity_age_s":e.age().as_secs(),"waiting_for":e.waiting,"attempt":e.attempt,
            "output":e.output.as_ref().map(|o|o.summary(false))
        })).collect())
    }

    /// Passive context is metadata only. It never consumes a review event:
    /// context building can be retried or omit an optional note. Output counters stay
    /// in process_output: the note is repeated whenever its text changes.
    pub fn context(&self) -> Vec<String> {
        self.0.lock().values().filter(|e| e.next_review <= Instant::now())
            .filter_map(|e| e.output.as_ref()).map(|output|format!(
                "Background work due for review: process {}. Compare activity against expected progress; use process_output to diagnose before stopping or waiting again.", output.summary(false)["process_id"]
            )).collect()
    }

    pub fn tool(&self, call: &ToolCall) -> Operation {
        let waiting = matches!(call.name.as_str(), "agent_wait" | "process_wait").then(|| {
            ["id", "ids", "also"]
                .into_iter()
                .filter_map(|key| call.arguments.get(key))
                .flat_map(|v| v.as_array().map_or(std::slice::from_ref(v), Vec::as_slice))
                .filter(|v| v.is_string() || v.is_u64())
                .map(ToString::to_string)
                .collect()
        });
        self.start(&call.name, waiting, None)
    }

    pub fn start(
        &self,
        name: &str,
        waiting: Option<Vec<String>>,
        attempt: Option<AttemptNumber>,
    ) -> Operation {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();
        self.0.lock().insert(
            id,
            Entry {
                name: name.to_owned(),
                started: now,
                activity: now,
                waiting,
                attempt,
                next_review: now + QUIET,
                interval: QUIET,
                output: None,
                tool_call: None,
            },
        );
        self.0.changed.send_replace(());
        Operation {
            registry: self.clone(),
            id,
        }
    }

    pub fn snapshot(&self, owner: Option<String>) -> Vec<OperationSnapshot> {
        self.0
            .lock()
            .iter()
            .map(|(&id, e)| OperationSnapshot {
                id,
                owner: owner.clone(),
                name: e.name.clone(),
                elapsed: e.started.elapsed(),
                since_activity: e.age(),
                attempt: e.attempt,
                state: match &e.waiting {
                    Some(ids) => OperationState::Waiting(ids.clone()),
                    None if e.age() >= QUIET => OperationState::Quiet,
                    None => OperationState::Running,
                },
            })
            .collect()
    }

    /// Subscribe before looking for a deadline, including work admitted while
    /// the coordinator was already waiting. No idle polling or per-tool timers.
    pub async fn review(&self, owner: Option<String>) -> serde_json::Value {
        let mut changed = self.0.changed.subscribe();
        loop {
            let deadline = {
                let mut live = self.0.lock();
                let next = live
                    .iter_mut()
                    .filter(|(_, e)| {
                        e.waiting.is_none() && (owner.is_some() || e.name != "worker_turn")
                    })
                    .min_by_key(|(_, e)| e.next_review);
                match next {
                    Some((&id, e)) if e.next_review <= Instant::now() => {
                        e.interval = (e.interval * 2).min(Duration::from_secs(600));
                        e.next_review = Instant::now() + e.interval;
                        agentor_diagnostics::info!(
                            event = "operation_review",
                            operation_id = id,
                            operation = e.name,
                            attempt = e.attempt
                        );
                        return serde_json::json!({"event":"review_progress", "owner":owner, "operation":e.name,
                            "operation_id":id,"attempt":e.attempt,"elapsed_s":e.started.elapsed().as_secs(),
                            "activity_age_s":e.age().as_secs(),"output":e.output.as_ref().map(|o|o.summary(false)),
                            "hint":"Assess progress versus the previous checkpoint. Inspect process_output for your own process or agent_status for a worker. Check dependencies and repeated output before stopping a specific stalled task. Silence alone is inconclusive. Do not relaunch live work."});
                    }
                    Some((_, e)) => Some(e.next_review),
                    None => None,
                }
            };
            match deadline {
                Some(at) => {
                    tokio::select! { _ = tokio::time::sleep_until(at) => (), _ = changed.changed() => () }
                }
                None => {
                    let _ = changed.changed().await;
                }
            }
        }
    }
}

impl Operation {
    pub fn attach(&self, call: String, output: crate::command::watchdog::Output) {
        if let Some(entry) = self.registry.0.lock().get_mut(&self.id) {
            entry.output = Some(output);
            entry.tool_call = Some(call);
        }
    }
    pub fn activity(&self) {
        if let Some(entry) = self.registry.0.lock().get_mut(&self.id) {
            entry.activity = Instant::now();
        }
    }
}

impl Drop for Operation {
    fn drop(&mut self) {
        self.registry.0.lock().remove(&self.id);
        self.registry.0.changed.send_replace(());
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn supervisor_reviews_live_work_with_backoff_and_releases_cancelled_entries() {
    let registry = Supervisor::default();
    let waiting = registry.start("process_wait", Some(vec!["3".into()]), None);
    let review = registry.review(None);
    tokio::pin!(review);
    assert!(futures_util::poll!(&mut review).is_pending());
    let operation = registry.start("test", None, Some(41));
    let output = crate::command::watchdog::Output::new(true);
    output.bind(3);
    output.observe(0, b"private\nprivate\n");
    operation.attach("test-call".into(), output.clone());
    assert_eq!(registry.tool_output()[0].1[0], "private\nprivate\n");
    output.observe(1, b"later\n");
    assert_eq!(registry.tool_output()[0].1[1], "later\n");
    tokio::time::advance(QUIET).await;
    let notice = review.await;
    assert_eq!(notice["event"], "review_progress");
    assert_eq!(notice["output"]["process_id"], 3);
    assert_eq!(notice["output"]["repeated_lines"], 1);
    assert!(!notice.to_string().contains("private"));
    tokio::time::advance(QUIET).await;
    assert!(futures_util::poll!(Box::pin(registry.review(None))).is_pending());
    tokio::time::advance(QUIET).await;
    assert_eq!(registry.review(None).await["attempt"], 41);
    drop(operation);
    assert!(futures_util::poll!(Box::pin(registry.review(None))).is_pending());
    drop(waiting);
    assert!(registry.snapshot(None).is_empty());
}
