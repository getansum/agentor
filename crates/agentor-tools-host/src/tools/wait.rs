//! Event selection for read-only waits. Dropping these futures never cancels a
//! worker or a command. Only the regular model boundary claims pending input.
use agentor_executor::supervisor::Supervisor;
use agentor_session_store::PendingInput;

use super::{AgentMailbox, Dispatcher, ProcessTask};
use futures_util::{StreamExt, stream::FuturesUnordered};
use serde_json::{Value, json};
use std::{collections::BTreeSet, future::pending};

#[cfg(test)]
use std::sync::Arc;

#[derive(Default)]
pub(super) struct Observation {
    finished: BTreeSet<usize>,
    board: Vec<agentor_agents::WorkItem>,
    unread: usize,
}

impl Dispatcher {
    /// Snapshot before inference so that changes while the model is deciding
    /// what to wait for are not missed. Never consume receipts here.
    pub fn observe_dependencies(&mut self, unread: usize) -> Result<(), agentor_agents::TeamError> {
        self.observation = Observation {
            finished: self
                .processes
                .tasks
                .list()
                .into_iter()
                .filter(|p| p.snapshot().outcome.is_some())
                .map(|p| p.id().0)
                .collect(),
            board: self
                .mailbox
                .as_ref()
                .map(AgentMailbox::work_items)
                .transpose()?
                .unwrap_or_default(),
            unread,
        };
        Ok(())
    }

    pub fn wait_events(&self) -> WaitEvents {
        let mut monitors = vec![(None, self.supervisor.clone())];
        if let Some(delegation) = self.delegation.as_ref() {
            monitors.extend(delegation.host.worker_monitors());
        }
        WaitEvents {
            mailbox: self.mailbox.clone(),
            board: self.observation.board.clone(),
            unread: self.observation.unread,
            processes: self
                .processes
                .tasks
                .list()
                .into_iter()
                .filter(|p| !self.observation.finished.contains(&p.id().0))
                .collect(),
            monitors,
        }
    }
}

pub struct WaitEvents {
    mailbox: Option<AgentMailbox>,
    board: Vec<agentor_agents::WorkItem>,
    unread: usize,
    processes: Vec<ProcessTask>,
    monitors: Vec<(Option<String>, Supervisor)>,
}

impl WaitEvents {
    pub async fn next(self, input: &PendingInput) -> Value {
        let mut processes = self
            .processes
            .into_iter()
            .map(|p| async move {
                p.wait().await;
                agentor_executor::command::process_summary(p.id().0, &p.snapshot())
            })
            .collect::<FuturesUnordered<_>>();
        let mut monitors = self
            .monitors
            .into_iter()
            .map(|(owner, registry)| async move { registry.review(owner).await })
            .collect::<FuturesUnordered<_>>();
        let event = tokio::select! {
            biased;
            () = input.wait_for_guidance() => json!({"event":"guidance"}),
            Some(result) = processes.next() => json!({"event":"process_finished", "process":result}),
            event = team_event(self.mailbox, self.unread, self.board) => event,
            Some(event) = monitors.next() => event,
        };
        agentor_diagnostics::info!(event = "wait_yielded", reason = event["event"].as_str());
        json!({"status":"wait_yielded", "notice":event, "cancelled":false,
            "next":"Review the event. The wait ended without cancelling its dependencies. Resume waiting if still blocked."})
    }
}

async fn team_event(
    mailbox: Option<AgentMailbox>,
    unread: usize,
    board: Vec<agentor_agents::WorkItem>,
) -> Value {
    let Some(mailbox) = mailbox else {
        return pending().await;
    };
    let mut changes = mailbox.subscribe();
    loop {
        match (mailbox.unread(), mailbox.work_items()) {
            (Ok(count), _) if count > unread => {
                return json!({"event":"team_mail", "unread":count, "next":"team_receive"});
            }
            (_, Ok(items)) if items != board => {
                return json!({"event":"board_changed", "next":"team_board"});
            }
            (Err(_), _) | (_, Err(_)) => return json!({"event":"team_unavailable"}),
            _ => (),
        }
        if changes.changed().await.is_err() {
            return json!({"event":"team_unavailable"});
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn supervisor_rechecks_board_and_other_completions_even_before_subscribing()
-> Result<(), Box<dyn std::error::Error>> {
    use agentor_agents::{
        AgentInstanceId, AgentProfileId, Member, Team, TeamId, WorkItemId, WorkItemSpec,
    };
    use agentor_tasks::{TaskInfo, TaskKind, TaskOutcome, TaskOwner};
    let team = Arc::new(Team::new(
        TeamId("local".into()),
        "review".into(),
        Member {
            instance_id: AgentInstanceId("coordinator".into()),
            profile_id: AgentProfileId("default".into()),
            identity_id: None,
        },
    ));
    let mailbox = AgentMailbox::coordinator(team.clone());
    let input = PendingInput::default();
    let processes = super::commands::Processes::default();
    let other = processes.tasks.spawn(
        TaskInfo {
            initiator: "exec".into(),
            owner: TaskOwner::Runtime,
            parent: None,
            workspace: Default::default(),
            kind: TaskKind::Process,
        },
        |_| async { TaskOutcome::Completed(json!({"success":true,"stdout":"private"})) },
    );
    let events = |processes| WaitEvents {
        mailbox: Some(mailbox.clone()),
        board: vec![],
        unread: 0,
        processes,
        monitors: vec![],
    };
    let before = events(vec![other.clone()]);
    other.wait().await;
    team.add_work_item(WorkItemSpec {
        id: WorkItemId("fix".into()),
        expected_result: "verified".into(),
        dependencies: BTreeSet::new(),
    })?;
    let event =
        tokio::time::timeout(std::time::Duration::from_secs(2), before.next(&input)).await?;
    assert_eq!(event["notice"]["event"], "process_finished");
    assert!(!event.to_string().contains("private"));
    let event = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        events(vec![]).next(&input),
    )
    .await?;
    assert_eq!(event["notice"]["event"], "board_changed");
    Ok(())
}
