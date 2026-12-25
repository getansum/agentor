//! Translate runtime task state into the inline terminal activity list.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use agentor_protocol::{
    ProposalId, ProposalStatus, SessionInstanceId, SessionPhase, StaleReason, TaskIdentity,
    TaskProjection, TaskState, TaskType, TimelineUpdate,
};
use agentor_runtime::{SessionHandle, goal::GoalSnapshot};
use agentor_tui::TerminalStatus;
use tokio::{sync::Notify, task::JoinHandle};

/// Notices belong to the console and survive a change of the watched session.
#[derive(Clone, Default)]
pub(super) struct Notices(Arc<PendingNotices>);

#[derive(Default)]
struct PendingNotices {
    turns: Mutex<BTreeMap<usize, String>>,
    /// The last announced state of each session's proposals, by the kind of
    /// proposal: a one-time model and a project setting.
    proposals: Mutex<HashMap<(SessionInstanceId, bool), (ProposalId, ProposalStatus)>>,
    messages: Mutex<Vec<String>>,
    ready: Notify,
}

impl Notices {
    pub(super) fn track_turn(&self, id: usize, label: Option<String>) {
        if let Ok(mut turns) = self.0.turns.lock() {
            if let Some(label) = label {
                turns.insert(id, label);
            } else {
                turns.remove(&id);
            }
            self.0.ready.notify_one();
        }
    }

    pub(super) fn push(&self, message: String) {
        // TerminalStatus draws these lines directly, bypassing TerminalRenderer.
        let message = message.escape_debug().to_string();
        if let Ok(mut pending) = self.0.messages.lock() {
            pending.push(message);
            self.0.ready.notify_one();
        }
    }

    /// Announces a change of the session's proposals once, whoever notices it
    /// first: the activity task or the chat loop.
    pub(super) fn proposal(&self, session: &SessionHandle) {
        let instance = session.instance_id();
        if let Some(proposal) = session.model_proposal() {
            self.announce(
                (instance, false),
                (proposal.proposal_id.clone(), proposal.status),
                proposal.reason,
                || super::next_model::notice(&proposal),
            );
        }
        if let Some(proposal) = session.setting_proposal() {
            self.announce(
                (instance, true),
                (proposal.proposal_id.clone(), proposal.status),
                proposal.reason,
                || super::default_model::notice(&proposal),
            );
        }
    }

    fn announce(
        &self,
        source: (SessionInstanceId, bool),
        now: (ProposalId, ProposalStatus),
        reason: Option<StaleReason>,
        message: impl FnOnce() -> Option<String>,
    ) {
        let Ok(mut seen) = self.0.proposals.lock() else {
            return;
        };
        let last = seen.insert(source, now.clone());
        drop(seen);
        // An instance that replaced another one repeats how its proposal ended.
        let repeated =
            last.is_none() && !now.1.is_open() && reason != Some(StaleReason::ModelChanged);
        if last.as_ref() != Some(&now)
            && !repeated
            && let Some(message) = message()
        {
            self.push(message);
        }
    }

    pub(super) fn drain(&self) -> Vec<String> {
        self.0
            .messages
            .lock()
            .map_or_else(|_| Vec::new(), |mut pending| std::mem::take(&mut *pending))
    }
}

pub(super) struct Activity(JoinHandle<()>);

impl Activity {
    pub(super) async fn stop(mut self) {
        self.0.abort();
        let _ = (&mut self.0).await;
    }

    pub(super) fn watch(
        session: &SessionHandle,
        manager: Option<&agentor_runtime::interactive::InteractiveSessions>,
        status: TerminalStatus,
        notices: Notices,
    ) -> Self {
        let mut others: Vec<_> = manager
            .into_iter()
            .flat_map(|sessions| sessions.background_sessions())
            .map(|(number, handle)| {
                let mut tasks = Tasks::default();
                for task in handle.task_projections() {
                    tasks.observe(task);
                }
                (number, handle, tasks)
            })
            .collect();
        let timeline = session.follow();
        let mut context_updates = session.subscribe_context();
        let mut input_updates = session.pending_input().subscribe();
        let mut goal_updates = session.subscribe_goal();
        let mut proposals = session.subscribe_model_proposal();
        let mut settings = session.subscribe_setting_proposal();
        let session = session.clone();
        Self(tokio::spawn(async move {
            let mut covered = context_updates.borrow().map_or((0, 0), |r| {
                (r.summarized_history_turns, r.summarized_messages)
            });
            let mut last_loss = context_updates
                .borrow()
                .map(|r| (r.unsummarized_history_turns(), r.automatic_summary_failed));
            if update_goal(&status, &mut goal_updates).is_err() {
                return;
            }
            if let Some(report) = *context_updates.borrow_and_update()
                && update_context(&status, report).is_err()
            {
                return;
            }
            let Ok(mut timeline) = timeline else {
                return;
            };
            let mut tasks = Tasks::default();
            let mut clock = tokio::time::interval(Duration::from_secs(1));
            let mut animation = tokio::time::interval(Duration::from_millis(120));
            animation.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let coordination = session.runtime().coordination();
            loop {
                let mut messages = Vec::new();
                tokio::select! {
                    Ok(()) = input_updates.changed() => {
                        if super::pending_input::display(session.pending_input(), &status).is_err() { break; }
                        continue;
                    }
                    Ok(()) = goal_updates.changed() => {
                        if update_goal(&status, &mut goal_updates).is_err() { break; }
                        continue;
                    }
                    Ok(()) = context_updates.changed() => {
                        if let Some(report) = *context_updates.borrow_and_update() {
                            if update_context(&status, report).is_err() { break; }
                            if report.summarized_history_turns > covered.0 {
                                messages.push(format!("Summarized {} earlier turn(s) · user requests retained", report.summarized_history_turns - covered.0));
                            } else if report.summarized_messages > covered.1 {
                                messages.push("Summarized earlier steps of this turn · user requests retained".into());
                            }
                            covered = (report.summarized_history_turns, report.summarized_messages);
                            let loss = (report.unsummarized_history_turns(), report.automatic_summary_failed);
                            if loss.0 > 0 && Some(loss) != last_loss {
                                let reason = if loss.1 { "Automatic summarization failed. " } else { "" };
                                messages.push(format!("{reason}{} earlier turn(s) omitted without a summary · original history unchanged", loss.0));
                            }
                            last_loss = Some(loss);
                        }
                        if messages.is_empty() { continue; }
                    }
                    _ = animation.tick() => {
                        if status.refresh().is_err() { break; }
                        continue;
                    }
                    Ok(()) = proposals.changed() => { proposals.borrow_and_update(); }
                    Ok(()) = settings.changed() => { settings.borrow_and_update(); }
                    _ = notices.0.ready.notified() => {},
                    _ = clock.tick() => {},
                    update = timeline.recv() => {
                        let state = match update {
                            Ok(Some(TimelineUpdate::State(state))) => *state,
                            Ok(Some(TimelineUpdate::Timeline(timeline))) => timeline.state,
                            Ok(Some(TimelineUpdate::Record(_))) => continue,
                            Ok(None) | Err(_) => break,
                        };
                        for task in state.tasks {
                            messages.extend(tasks.observe(task).map(|line| with_task_label(&session, task.id, line)));
                        }
                    }
                }
                let mut rows = agent_rows(&coordination, "");
                rows.extend(
                    tasks
                        .rows()
                        .map(|(id, row)| with_task_label(&session, id, row)),
                );
                for (number, owner, tracked) in &mut others {
                    let prefix = format!("session #{number} · ");
                    for task in owner.task_projections() {
                        if let Some(message) = tracked.observe(task) {
                            messages.push(format!(
                                "{prefix}{}",
                                with_task_label(owner, task.id, message)
                            ));
                        }
                    }
                    rows.extend(tracked.rows().map(|(id, row)| {
                        let row = with_task_label(owner, id, row);
                        let (marker, label) =
                            row.trim_start().split_once(' ').unwrap_or(("•", &row));
                        format!("  {marker} {prefix}{label}")
                    }));
                    rows.extend(agent_rows(&owner.coordination(), &prefix));
                }
                if let Ok(turns) = notices.0.turns.lock() {
                    rows.extend(turns.values().map(|label| format!("  • {label}")));
                }
                let count = rows.len();
                if count > 3 {
                    rows.truncate(2);
                    rows.push(format!("  … {} more in background", count - 2));
                }
                notices.proposal(&session);
                messages.extend(notices.drain());
                if status.background(rows, count, &messages).is_err() {
                    break;
                }
            }
        }))
    }
}

fn update_goal(
    status: &TerminalStatus,
    updates: &mut tokio::sync::watch::Receiver<Option<GoalSnapshot>>,
) -> std::io::Result<()> {
    let label = updates.borrow_and_update().as_ref().map(super::goal::line);
    status.session_goal(label)
}

fn update_context(
    status: &TerminalStatus,
    report: agentor_runtime::ContextReport,
) -> std::io::Result<()> {
    let window = report.budget.map(|budget| budget.window_tokens);
    status.context_usage(super::context::status_label(window, Some(report)))
}

impl Drop for Activity {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn agent_rows(
    coordination: &agentor_runtime::coordination::Coordination,
    prefix: &str,
) -> Vec<String> {
    coordination
        .list()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|agent| {
            let name = agent.member.instance_id.0.escape_debug();
            match agent.phase {
                SessionPhase::WaitingForAnswer(question) => Some(format!(
                    "  ? {prefix}/question · {name} · {}",
                    question.text
                )),
                SessionPhase::Running | SessionPhase::AnswerRecorded(_) => {
                    Some(format!("  • {prefix}{name} · working"))
                }
                _ => None,
            }
        })
        .collect()
}

#[derive(Default)]
struct Tasks {
    tracked: HashMap<TaskIdentity, (TaskState, Instant)>,
    active: Vec<TaskIdentity>,
}

impl Tasks {
    fn observe(&mut self, task: TaskProjection) -> Option<String> {
        // Turns already have a receipt observer with an actionable /turn ID.
        if task.id.task_type == TaskType::Turn {
            return None;
        }
        let previous = self.tracked.get(&task.id).copied();
        if previous.is_some_and(|(state, _)| state == task.status) {
            return None;
        }
        self.tracked.insert(task.id, (task.status, Instant::now()));
        if task.status.is_terminal() {
            self.active.retain(|id| *id != task.id);
            return previous.filter(|(state, _)| !state.is_terminal()).map(|_| {
                let indicator = if task.status == TaskState::Completed {
                    "✓"
                } else {
                    "!"
                };
                format!(
                    "{indicator} {} · {}",
                    label(task.id),
                    state_label(task.status)
                )
            });
        }
        if previous.is_none() {
            self.active.push(task.id);
        }
        None
    }

    fn rows(&self) -> impl Iterator<Item = (TaskIdentity, String)> + '_ {
        self.active.iter().map(|id| {
            let (state, since) = self.tracked[id];
            let marker = if state == TaskState::Queued {
                "○"
            } else {
                "•"
            };
            (
                *id,
                format!(
                    "  {marker} {} · {} · {}s",
                    label(*id),
                    state_label(state),
                    since.elapsed().as_secs()
                ),
            )
        })
    }
}

fn with_task_label(session: &SessionHandle, id: TaskIdentity, line: String) -> String {
    let detail = match id.task_type {
        TaskType::Process => session.process_label(id),
        TaskType::Wakeup => session
            .tasks_by_type(TaskType::Wakeup)
            .ok()
            .and_then(|tasks| tasks.into_iter().find(|task| task.key.identity() == id))
            .map(|task| task.info.initiator.escape_debug().to_string()),
        _ => None,
    };
    // Put the detail before the state so it remains identifiable in narrow terminals.
    match detail {
        Some(detail) => line.replacen(" · ", &format!(" · {detail} · "), 1),
        None => line,
    }
}

fn label(id: TaskIdentity) -> String {
    let category = match id.task_type {
        TaskType::Process => "Process",
        TaskType::Wakeup => "Wakeup",
        TaskType::Prompt => "Background prompt",
        TaskType::WorkflowCheck => "Workflow check",
        TaskType::Compaction => "Compaction",
        TaskType::Turn => "Turn",
        TaskType::Agent => "Agent",
    };
    format!("{category} #{}", id.local_number)
}

fn state_label(state: TaskState) -> &'static str {
    match state {
        TaskState::Queued => "queued",
        TaskState::Running => "running",
        TaskState::Cancelling => "cancelling",
        TaskState::Completed => "completed",
        TaskState::Failed => "failed",
        TaskState::Cancelled => "cancelled",
        TaskState::Interrupted => "interrupted",
    }
}
