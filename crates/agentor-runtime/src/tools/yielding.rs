//! Prepare one wakeup. The runtime owns the handle after a yielded turn and
//! decides whether persistence and session state permit automatic continuation.
use super::{Dispatcher, Extensions, SetPermissionModeError, commands, install_catalog};
use crate::{coordination::TrackedTurn, tasks::ProcessTask, team::AgentInstanceId};
use agentor_core::Session;
use agentor_model::ToolCall;
use agentor_tasks::{TaskId, TaskStatus};
use futures_util::FutureExt;
use serde_json::{Value, json};
use std::error::Error;
use tokio::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct YieldState {
    pub(super) enabled: bool,
    allowed: bool,
    pending: Option<WakeTrigger>,
    sequence: u64,
    reason: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    process_id: Option<usize>,
    monitor: Option<String>,
    agent_id: Option<String>,
    seconds: Option<u64>,
    reason: String,
}

pub(crate) enum WakeTrigger {
    Process(ProcessTask),
    Monitor {
        id: u64,
        task: ProcessTask,
        matched: tokio::sync::watch::Receiver<Option<&'static str>>,
    },
    Agent {
        id: u64,
        agent: AgentInstanceId,
        turn: TrackedTurn,
    },
    Timer {
        id: u64,
        deadline: Instant,
        seconds: u64,
    },
}

impl Dispatcher {
    pub(crate) fn enable_yield(
        &mut self,
        session: &mut Session,
    ) -> Result<(), SetPermissionModeError> {
        if !self.yielding.enabled {
            install_catalog(
                session,
                self.policy,
                self.editing.format,
                Extensions {
                    yield_enabled: true,
                    ..self.extensions()
                },
            )?;
            self.yielding.enabled = true;
        }
        Ok(())
    }

    pub(crate) fn set_yield_allowed(&mut self, allowed: bool) {
        self.yielding.allowed = allowed;
    }

    pub(crate) fn yield_pending(&self) -> bool {
        self.yielding.pending.is_some()
    }

    pub(crate) fn take_yield(&mut self) -> Option<(WakeTrigger, String)> {
        self.yielding
            .pending
            .take()
            .map(|t| (t, std::mem::take(&mut self.yielding.reason)))
    }

    pub(super) fn session_yield(&mut self, call: &ToolCall) -> Result<Value, Box<dyn Error>> {
        if !self.yielding.enabled || self.local_only {
            return Err("session_yield is unavailable in this session".into());
        }
        if !self.yielding.allowed {
            return Err("session_yield denied: automatic turn budget exhausted, wakeup already reserved or completion requested".into());
        }
        if self.yield_pending() {
            return Err("a wakeup is already pending".into());
        }
        let Request {
            process_id,
            monitor,
            agent_id,
            seconds,
            reason,
        } = serde_json::from_value(Value::Object(call.arguments.clone()))?;
        if reason.trim().is_empty() {
            return Err("session_yield requires a non-empty reason".into());
        }
        if monitor
            .as_ref()
            .is_some_and(|text| process_id.is_none() || text.is_empty() || text.len() > 512)
        {
            return Err("monitor requires process_id and a literal of 1–512 bytes".into());
        }
        if call.arguments.len() != 2 + usize::from(monitor.is_some()) {
            return Err("provide exactly one of process_id, agent_id or seconds".into());
        }
        self.yielding.reason = reason
            .chars()
            .filter(|c| !c.is_control())
            .take(160)
            .collect();
        // Process wakes retain their legacy task IDs. Allocate other receipts
        // downwards within the exact integer range of JSON clients.
        let id = (1_u64 << 53) - 1 - self.yielding.sequence;
        if let Some(seconds) = seconds {
            if !(1..=86400).contains(&seconds) {
                return Err("seconds must be between 1 and 86400".into());
            }
            self.yielding.sequence += 1;
            self.yielding.pending = Some(WakeTrigger::Timer {
                id,
                seconds,
                deadline: Instant::now() + Duration::from_secs(seconds),
            });
            return Ok(json!({"status":"armed","wake_id":id,"seconds":seconds}));
        }
        if let Some(agent_id) = agent_id {
            let agent = AgentInstanceId(agent_id);
            let owner = self
                .delegation()
                .ok_or("delegation is disabled")?
                .coordination()?;
            let Some(turn) = owner.tracked_turn(&agent)? else {
                return Ok(json!({"status":"ready","agent_id":agent.0,"next":"agent_status"}));
            };
            if turn.done.clone().now_or_never().is_some() {
                return Ok(
                    json!({"status":"ready","agent_id":agent.0,"command_id":turn.id.0,"next":"agent_status"}),
                );
            }
            let result =
                json!({"status":"armed","wake_id":id,"agent_id":agent.0,"command_id":turn.id.0});
            self.yielding.sequence += 1;
            self.yielding.pending = Some(WakeTrigger::Agent { id, agent, turn });
            return Ok(result);
        }
        let process_id = process_id.ok_or("missing wake trigger")?;
        if !commands::available(self.policy) {
            return Err("process wakeups are unavailable in this session".into());
        }
        let task = self
            .processes
            .tasks
            .get(TaskId(process_id))
            .ok_or("unknown process ID in this session")?;
        if let Some(text) = monitor {
            let output = self
                .processes
                .live_output(process_id)
                .ok_or("monitor requires a captured non-PTY process")?;
            let matched = output.monitor(text);
            let snapshot = task.snapshot();
            let stream = *matched.borrow();
            if stream.is_some() || snapshot.outcome.is_some() {
                return Ok(
                    json!({"status":"ready","process_id":process_id,"matched":stream.is_some(),"stream":stream}),
                );
            }
            if snapshot.status == TaskStatus::Cancelling {
                return Err("cannot monitor a cancelling process".into());
            }
            self.yielding.sequence += 1;
            self.yielding.pending = Some(WakeTrigger::Monitor { id, task, matched });
            return Ok(json!({"status":"armed","process_id":process_id,"wake_id":id}));
        }
        // The handle retains its terminal outcome. TaskHandle::wait rechecks
        // after subscribing, including completion during history persistence.
        let snapshot = task.snapshot();
        if snapshot.outcome.is_some() {
            return Ok(json!({
                "status":"ready", "process_id":process_id,
                "process":crate::process::process_summary(process_id, &snapshot)
            }));
        }
        if snapshot.status == TaskStatus::Cancelling {
            return Err("cannot yield on a cancelling process".into());
        }
        self.yielding.pending = Some(WakeTrigger::Process(task));
        Ok(json!({"status":"armed", "process_id":process_id, "wake_id":process_id}))
    }
}
