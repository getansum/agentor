use std::collections::BTreeSet;
use std::sync::Barrier;
use std::thread;

use agentor_agents::{
    AgentInstanceId, AgentProfileId, DirectMessage, Member, Team, TeamError, TeamId, WorkItem,
    WorkItemId, WorkItemSpec, WorkOutcome, WorkStatus,
};

fn member(name: &str) -> Member {
    Member {
        instance_id: AgentInstanceId(name.into()),
        profile_id: AgentProfileId("worker".into()),
        identity_id: None,
    }
}

fn team() -> (Team, AgentInstanceId, AgentInstanceId, AgentInstanceId) {
    let coordinator = member("coordinator");
    let alice = member("alice");
    let bob = member("bob");
    let ids = (
        coordinator.instance_id.clone(),
        alice.instance_id.clone(),
        bob.instance_id.clone(),
    );
    let team = Team::new(TeamId("team".into()), "Ship feature".into(), coordinator);
    assert_eq!(team.add_member(alice), Ok(()));
    assert_eq!(team.add_member(bob), Ok(()));
    (team, ids.0, ids.1, ids.2)
}

fn message(from: &AgentInstanceId, to: &AgentInstanceId, body: &str) -> DirectMessage {
    DirectMessage {
        from: from.clone(),
        to: to.clone(),
        body: body.into(),
    }
}

fn work(id: &str, dependencies: BTreeSet<WorkItemId>) -> WorkItemSpec {
    WorkItemSpec {
        id: WorkItemId(id.into()),
        expected_result: id.into(),
        dependencies,
    }
}

#[test]
fn reads_one_work_item_by_exact_id_as_an_owned_snapshot() -> Result<(), TeamError> {
    let (team, _, alice, _) = team();
    let spec = work("draft", BTreeSet::new());
    let id = spec.id.clone();
    team.add_work_item(spec.clone())?;
    team.add_work_item(work("draft-notes", BTreeSet::from([id.clone()])))?;

    for unknown in ["Draft", "draf", "draft "] {
        let unknown = WorkItemId(unknown.into());
        assert_eq!(
            team.work_item(&unknown),
            Err(TeamError::UnknownWorkItem(unknown))
        );
    }

    let snapshot = team.work_item(&id)?;
    team.claim_work_item(&alice, &id)?;
    let artifacts = vec!["draft.md".into()];
    team.finish_work_item(&alice, &id, WorkOutcome::Completed, artifacts.clone())?;
    assert_eq!(
        snapshot,
        WorkItem {
            goal: None,
            spec: spec.clone(),
            status: WorkStatus::Open,
            artifacts: vec![],
        }
    );
    assert_eq!(
        team.work_item(&id)?,
        WorkItem {
            goal: None,
            spec,
            status: WorkStatus::Completed(alice),
            artifacts,
        }
    );
    Ok(())
}

#[test]
fn routes_messages_to_the_recipient_in_enqueue_order() {
    let (team, coordinator, alice, bob) = team();
    let unknown = AgentInstanceId("unknown".into());
    let first = message(&bob, &alice, "first");
    let second = message(&coordinator, &alice, "second");
    let reply = message(&alice, &bob, "reply");
    assert_eq!(team.send_direct(first.clone()), Ok(()));
    assert_eq!(team.send_direct(second.clone()), Ok(()));
    assert_eq!(team.send_direct(reply.clone()), Ok(()));
    assert_eq!(
        team.send_direct(message(&unknown, &alice, "invalid sender")),
        Err(TeamError::UnknownMember(unknown.clone()))
    );
    assert_eq!(
        team.send_direct(message(&alice, &unknown, "invalid recipient")),
        Err(TeamError::UnknownMember(unknown.clone()))
    );
    assert_eq!(
        team.receive_direct(&unknown),
        Err(TeamError::UnknownMember(unknown))
    );
    assert_eq!(
        team.add_member(member("alice")),
        Err(TeamError::MemberExists(alice.clone()))
    );
    assert_eq!(team.receive_direct(&coordinator), Ok(None));
    assert_eq!(team.receive_direct(&bob), Ok(Some(reply)));
    assert_eq!(team.receive_direct(&alice), Ok(Some(first)));
    assert_eq!(team.receive_direct(&alice), Ok(Some(second)));
    assert_eq!(team.receive_direct(&alice), Ok(None));
}

#[test]
fn peeks_at_the_recipient_queue_without_consuming_messages() -> Result<(), TeamError> {
    let (team, coordinator, alice, bob) = team();
    let unknown = AgentInstanceId("Alice".into());
    let first = message(&bob, &alice, "first");
    let second = message(&coordinator, &alice, "second");
    team.send_direct(first.clone())?;
    team.send_direct(second.clone())?;

    assert_eq!(
        team.peek_direct(&unknown),
        Err(TeamError::UnknownMember(unknown))
    );
    assert_eq!(team.peek_direct(&bob)?, None);
    assert_eq!(team.peek_direct(&alice)?, Some(first.clone()));
    assert_eq!(team.peek_direct(&alice)?, Some(first.clone()));
    assert_eq!(team.receive_direct(&alice)?, Some(first));
    assert_eq!(team.peek_direct(&alice)?, Some(second.clone()));
    assert_eq!(team.receive_direct(&alice)?, Some(second));
    assert_eq!(team.peek_direct(&alice)?, None);
    Ok(())
}

#[test]
fn only_one_concurrent_claim_succeeds() -> thread::Result<()> {
    let (team, coordinator, alice, bob) = team();
    for coordinator_assigns in [false, true] {
        let spec = work(&format!("race-{coordinator_assigns}"), BTreeSet::new());
        let id = spec.id.clone();
        assert_eq!(team.add_work_item(spec), Ok(()));
        let start = Barrier::new(2);

        let (alice_result, bob_result) = thread::scope(|scope| {
            let alice_result = scope.spawn(|| {
                start.wait();
                team.claim_work_item(&alice, &id)
            });
            let bob_result = scope.spawn(|| {
                start.wait();
                if coordinator_assigns {
                    team.assign_work_item(&coordinator, &id, &bob)
                } else {
                    team.claim_work_item(&bob, &id)
                }
            });
            Ok((alice_result.join()?, bob_result.join()?))
        })?;

        let unavailable = TeamError::WorkItemUnavailable(id.clone());
        let winner = match (alice_result, bob_result) {
            (Ok(()), Err(error)) if error == unavailable => alice.clone(),
            (Err(error), Ok(())) if error == unavailable => bob.clone(),
            results => panic!("expected exactly one winner, got {results:?}"),
        };
        assert!(team.work_items().is_ok_and(|items| {
            items.into_iter().any(|item| {
                item.spec.id == id && item.status == WorkStatus::Assigned(winner.clone())
            })
        }));
    }
    Ok(())
}

#[test]
fn coordinator_can_unassign_only_assigned_items() -> Result<(), TeamError> {
    let (team, coordinator, alice, bob) = team();
    let spec = work("draft", BTreeSet::new());
    let item = &spec.id;
    assert_eq!(
        team.unassign_work_item(&coordinator, item),
        Err(TeamError::UnknownWorkItem(item.clone()))
    );
    team.add_work_item(spec.clone())?;
    let unavailable = Err(TeamError::WorkItemUnavailable(item.clone()));
    assert_eq!(team.unassign_work_item(&coordinator, item), unavailable);

    team.assign_work_item(&coordinator, item, &alice)?;
    assert_eq!(
        team.unassign_work_item(&alice, item),
        Err(TeamError::NotCoordinator(alice.clone()))
    );
    assert!(team.ready_work_items()?.is_empty());
    team.unassign_work_item(&coordinator, item)?;
    assert_eq!(
        team.ready_work_items()?,
        vec![WorkItem {
            goal: None,
            spec: spec.clone(),
            status: WorkStatus::Open,
            artifacts: vec![],
        }]
    );
    team.assign_work_item(&coordinator, item, &bob)?;
    assert_eq!(
        team.finish_work_item(&alice, item, WorkOutcome::Completed, vec![]),
        Err(TeamError::NotAssignee {
            item: item.clone(),
            member: alice,
        })
    );
    team.finish_work_item(&bob, item, WorkOutcome::Completed, vec![])?;
    assert!(team.ready_work_items()?.is_empty());
    Ok(())
}

#[test]
fn coordinator_can_retry_only_failed_items() -> Result<(), TeamError> {
    let (team, coordinator, alice, bob) = team();
    let prerequisite = work("draft", BTreeSet::new());
    let spec = work("review", BTreeSet::from([prerequisite.id.clone()]));
    let item = &spec.id;
    let dependent = work("publish", BTreeSet::from([item.clone()]));
    assert_eq!(
        team.retry_work_item(&coordinator, item),
        Err(TeamError::UnknownWorkItem(item.clone()))
    );
    team.add_work_item(prerequisite.clone())?;
    team.add_work_item(spec.clone())?;
    team.add_work_item(dependent.clone())?;
    let unavailable = Err(TeamError::WorkItemUnavailable(item.clone()));
    assert_eq!(team.retry_work_item(&coordinator, item), unavailable);
    team.claim_work_item(&alice, &prerequisite.id)?;
    team.finish_work_item(&alice, &prerequisite.id, WorkOutcome::Completed, vec![])?;
    team.claim_work_item(&alice, item)?;
    assert_eq!(team.retry_work_item(&coordinator, item), unavailable);
    team.finish_work_item(
        &alice,
        item,
        WorkOutcome::Failed,
        vec!["failure.log".into()],
    )?;
    let failed = team.work_items()?;
    assert!(failed.contains(&WorkItem {
        goal: None,
        spec: spec.clone(),
        status: WorkStatus::Failed(alice.clone()),
        artifacts: vec!["failure.log".into()],
    }));
    assert_eq!(
        team.retry_work_item(&alice, item),
        Err(TeamError::NotCoordinator(alice.clone()))
    );
    assert_eq!(team.work_items()?, failed);

    team.retry_work_item(&coordinator, item)?;
    assert_eq!(team.retry_work_item(&coordinator, item), unavailable);
    assert_eq!(
        team.ready_work_items()?,
        vec![WorkItem {
            goal: None,
            spec: spec.clone(),
            status: WorkStatus::Open,
            artifacts: vec![],
        }]
    );
    let blocked = Err(TeamError::Blocked {
        item: dependent.id.clone(),
        dependency: item.clone(),
    });
    assert_eq!(team.claim_work_item(&alice, &dependent.id), blocked);
    team.claim_work_item(&bob, item)?;
    assert_eq!(team.claim_work_item(&alice, &dependent.id), blocked);
    team.finish_work_item(
        &bob,
        item,
        WorkOutcome::Completed,
        vec!["report.txt".into()],
    )?;
    let completed = team.work_items()?;
    assert_eq!(team.retry_work_item(&coordinator, item), unavailable);
    assert_eq!(team.work_items()?, completed);
    team.claim_work_item(&alice, &dependent.id)?;
    Ok(())
}

#[test]
fn both_assignment_paths_require_successful_dependencies() -> Result<(), TeamError> {
    let (team, coordinator, alice, bob) = team();
    for outcome in [WorkOutcome::Failed, WorkOutcome::Completed] {
        let prerequisite = work(&format!("prerequisite-{outcome:?}"), BTreeSet::new());
        let dependency = prerequisite.id.clone();
        let dependent = work(
            &format!("dependent-{outcome:?}"),
            BTreeSet::from([dependency.clone()]),
        );
        let item = dependent.id.clone();
        assert_eq!(
            team.add_work_item(dependent.clone()),
            Err(TeamError::UnknownDependency {
                item: item.clone(),
                dependency: dependency.clone(),
            })
        );
        team.add_work_item(prerequisite.clone())?;
        team.add_work_item(dependent.clone())?;
        assert_eq!(
            team.ready_work_items()?,
            vec![WorkItem {
                goal: None,
                spec: prerequisite,
                status: WorkStatus::Open,
                artifacts: vec![],
            }]
        );
        let blocked = Err(TeamError::Blocked {
            item: item.clone(),
            dependency: dependency.clone(),
        });
        assert_eq!(team.claim_work_item(&bob, &item), blocked);
        assert_eq!(team.assign_work_item(&coordinator, &item, &bob), blocked);
        assert_eq!(
            team.assign_work_item(&bob, &dependency, &alice),
            Err(TeamError::NotCoordinator(bob.clone()))
        );
        team.assign_work_item(&coordinator, &dependency, &alice)?;
        assert!(team.ready_work_items()?.is_empty());
        assert_eq!(team.claim_work_item(&bob, &item), blocked);
        assert_eq!(
            team.finish_work_item(&bob, &dependency, outcome, vec![]),
            Err(TeamError::NotAssignee {
                item: dependency.clone(),
                member: bob.clone(),
            })
        );
        team.finish_work_item(&alice, &dependency, outcome, vec!["result.txt".into()])?;
        let finished = team.work_items()?;
        assert_eq!(
            team.unassign_work_item(&coordinator, &dependency),
            Err(TeamError::WorkItemUnavailable(dependency.clone()))
        );
        assert_eq!(team.work_items()?, finished);
        match outcome {
            WorkOutcome::Completed => {
                assert_eq!(
                    team.ready_work_items()?,
                    vec![WorkItem {
                        goal: None,
                        spec: dependent,
                        status: WorkStatus::Open,
                        artifacts: vec![],
                    }]
                );
                assert_eq!(team.claim_work_item(&bob, &item), Ok(()));
            }
            WorkOutcome::Failed => {
                assert!(team.ready_work_items()?.is_empty());
                assert_eq!(team.claim_work_item(&bob, &item), blocked);
                assert_eq!(team.assign_work_item(&coordinator, &item, &bob), blocked);
            }
        }
    }
    Ok(())
}

#[test]
fn ready_work_items_returns_an_empty_or_id_ordered_snapshot() -> Result<(), TeamError> {
    let (team, _, _, _) = team();
    assert!(team.ready_work_items()?.is_empty());

    team.add_work_item(work("z", BTreeSet::new()))?;
    team.add_work_item(work("a", BTreeSet::new()))?;

    let ready = team.ready_work_items()?;
    assert_eq!(
        ready
            .iter()
            .map(|item| item.spec.id.0.as_str())
            .collect::<Vec<_>>(),
        vec!["a", "z"]
    );
    assert_eq!(team.ready_work_items()?, ready);
    Ok(())
}
