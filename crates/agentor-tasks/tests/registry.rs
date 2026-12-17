use std::future::{Future, pending};
use std::num::NonZeroU16;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Waker};

use agentor_tasks::{
    TaskInfo, TaskKind, TaskOutcome, TaskOwner, TaskRegistry, TaskStatus, wait_all, wait_any,
};
use tokio::runtime::Builder;
use tokio::sync::oneshot;

fn info(kind: TaskKind, owner: TaskOwner) -> TaskInfo {
    TaskInfo {
        initiator: "test".into(),
        owner,
        parent: None,
        workspace: "workspace".into(),
        kind,
    }
}

#[tokio::test]
async fn waiters_observe_the_same_outcome_before_and_after_completion() {
    let registry = TaskRegistry::<String, String>::default();
    let (release, gate) = oneshot::channel();
    let task = registry.spawn(info(TaskKind::Tool, TaskOwner::Runtime), |_| async {
        assert_eq!(gate.await, Ok(()));
        TaskOutcome::Completed("result".into())
    });
    let retained = registry.get(task.id());
    let Some(retained) = retained else {
        panic!("registered task must be available by ID");
    };
    let mut first_wait = pin!(task.wait());
    let mut second_wait = pin!(retained.wait());
    let mut context = Context::from_waker(Waker::noop());
    assert!(first_wait.as_mut().poll(&mut context).is_pending());
    assert!(second_wait.as_mut().poll(&mut context).is_pending());

    assert_eq!(release.send(()), Ok(()));
    let (first, second) = tokio::join!(first_wait, second_wait);
    assert_eq!(*first, TaskOutcome::Completed("result".into()));
    assert!(Arc::ptr_eq(&first, &second));
    assert!(Arc::ptr_eq(&first, &task.wait().await));
    assert!(!task.cancel());
    let snapshot = retained.snapshot();
    assert_eq!(snapshot.status, TaskStatus::Completed);
    assert!(snapshot.started_at.is_some());
    assert!(snapshot.finished_at.is_some());
}

#[tokio::test]
async fn subscription_observes_changes_and_ends_after_the_outcome() {
    let registry = TaskRegistry::<(), ()>::default();
    let (release, gate) = oneshot::channel();
    let task = registry.spawn(
        info(TaskKind::Tool, TaskOwner::Runtime),
        |token| async move {
            token.cancelled().await;
            assert_eq!(gate.await, Ok(()));
            TaskOutcome::Cancelled
        },
    );
    let mut subscription = task.subscribe();
    let queued = subscription.next().await.expect("initial snapshot");
    assert_eq!(queued.status, TaskStatus::Queued);
    assert!(queued.started_at.is_none());
    assert!(queued.outcome.is_none());

    let running = subscription.next().await.expect("running snapshot");
    assert_eq!(running.status, TaskStatus::Running);
    assert!(running.started_at.is_some());
    {
        let mut next = pin!(subscription.next());
        let mut context = Context::from_waker(Waker::noop());
        assert!(next.as_mut().poll(&mut context).is_pending());
        assert!(task.cancel());
    }
    let cancelling = subscription.next().await.expect("cancelling snapshot");
    assert_eq!(cancelling.status, TaskStatus::Cancelling);
    assert!(cancelling.outcome.is_none());

    assert_eq!(release.send(()), Ok(()));
    let finished = subscription.next().await.expect("final snapshot");
    assert_eq!(finished.status, TaskStatus::Cancelled);
    assert_eq!(finished.queued_at, queued.queued_at);
    assert_eq!(finished.started_at, running.started_at);
    assert!(finished.finished_at.is_some());
    let outcome = finished.outcome.expect("final outcome");
    assert_eq!(*outcome, TaskOutcome::Cancelled);
    assert!(Arc::ptr_eq(&outcome, &task.wait().await));
    assert!(subscription.next().await.is_none());
    assert!(subscription.next().await.is_none());
}

#[tokio::test]
async fn subscriptions_coalesce_changes_and_replay_the_saved_outcome() {
    let registry = TaskRegistry::<(), &'static str>::default();
    let task = registry.spawn(info(TaskKind::Tool, TaskOwner::Runtime), |_| async {
        TaskOutcome::Failed("failed")
    });
    let mut slow = task.subscribe();
    let mut unread = task.subscribe();
    assert_eq!(
        slow.next().await.expect("initial snapshot").status,
        TaskStatus::Queued
    );

    let outcome = task.wait().await;
    let mut late = task.subscribe();
    drop(task);
    drop(registry);

    for subscription in [&mut slow, &mut unread, &mut late] {
        let finished = subscription.next().await.expect("final snapshot");
        assert_eq!(finished.status, TaskStatus::Failed);
        assert!(Arc::ptr_eq(
            &finished.outcome.expect("final outcome"),
            &outcome
        ));
        assert!(subscription.next().await.is_none());
    }
}

#[tokio::test]
async fn wait_any_and_all_handle_saved_outcomes_and_empty_input() {
    let registry = TaskRegistry::<u8, &'static str>::default();
    let (release, gate) = oneshot::channel();
    let first = registry.spawn(info(TaskKind::Tool, TaskOwner::Runtime), |_| async {
        assert_eq!(gate.await, Ok(()));
        TaskOutcome::Completed(9)
    });
    let second = registry.spawn(info(TaskKind::Tool, TaskOwner::Runtime), |_| async {
        TaskOutcome::Failed("failed")
    });
    let tasks = [first, second.clone()];
    let failed = second.wait().await;
    assert_eq!(
        wait_any(&tasks).await,
        Some((second.id(), Arc::clone(&failed)))
    );
    assert_eq!(release.send(()), Ok(()));
    assert_eq!(
        wait_all(&tasks).await,
        [Arc::new(TaskOutcome::Completed(9)), failed]
    );
    assert_eq!(wait_any::<u8, &str>(&[]).await, None);
    assert!(wait_all::<u8, &str>(&[]).await.is_empty());
}

#[tokio::test]
async fn class_limit_and_owner_cancellation_preserve_the_running_slot_until_cleanup() {
    let registry = TaskRegistry::<(), ()>::new([(TaskKind::Tool, NonZeroU16::MIN)]);
    let owner = TaskOwner::Turn("turn".into());
    let (started, start) = oneshot::channel();
    let (observed, cancellation) = oneshot::channel();
    let (cleaned, cleanup) = oneshot::channel();
    let running = registry.spawn(info(TaskKind::Tool, owner.clone()), |token| async move {
        assert_eq!(started.send(()), Ok(()));
        token.cancelled().await;
        assert_eq!(observed.send(()), Ok(()));
        assert_eq!(cleanup.await, Ok(()));
        TaskOutcome::Cancelled
    });
    assert_eq!(start.await, Ok(()));

    let (invoked, invocation) = oneshot::channel();
    let queued = registry.spawn(info(TaskKind::Tool, owner.clone()), move |_| {
        let _ = invoked.send(());
        async { TaskOutcome::Completed(()) }
    });
    let next = registry.spawn(info(TaskKind::Tool, TaskOwner::Runtime), |_| async {
        TaskOutcome::Completed(())
    });
    let other_kind = registry.spawn(info(TaskKind::Agent, TaskOwner::Runtime), |_| async {
        TaskOutcome::Completed(())
    });
    assert_eq!(*other_kind.wait().await, TaskOutcome::Completed(()));
    assert_eq!(queued.snapshot().status, TaskStatus::Queued);
    assert_eq!(registry.cancel_owner(&owner), 2);
    assert_eq!(registry.cancel_owner(&owner), 0);
    assert_eq!(cancellation.await, Ok(()));
    assert_eq!(running.snapshot().status, TaskStatus::Cancelling);
    assert_eq!(*queued.wait().await, TaskOutcome::Cancelled);
    assert!(queued.snapshot().started_at.is_none());
    assert!(invocation.await.is_err());
    assert_eq!(next.snapshot().status, TaskStatus::Queued);

    assert_eq!(cleaned.send(()), Ok(()));
    assert_eq!(*running.wait().await, TaskOutcome::Cancelled);
    assert_eq!(*next.wait().await, TaskOutcome::Completed(()));
}

#[test]
fn stopping_runtime_publishes_interrupted_for_running_and_unpolled_tasks() {
    let registry = TaskRegistry::<(), ()>::default();
    let runtime = Builder::new_current_thread().build();
    let Ok(runtime) = runtime else {
        panic!("test runtime must initialize");
    };
    let (started, start) = oneshot::channel();
    let running = runtime.block_on(async {
        let task = registry.spawn(info(TaskKind::Tool, TaskOwner::Runtime), |_| async {
            assert_eq!(started.send(()), Ok(()));
            pending().await
        });
        assert_eq!(start.await, Ok(()));
        task
    });
    let unpolled = {
        let _entered = runtime.enter();
        registry.spawn(info(TaskKind::Tool, TaskOwner::Runtime), |_| async {
            TaskOutcome::Completed(())
        })
    };
    drop(runtime);

    for task in [running, unpolled] {
        let snapshot = task.snapshot();
        assert_eq!(snapshot.status, TaskStatus::Interrupted);
        assert_eq!(snapshot.outcome.as_deref(), Some(&TaskOutcome::Interrupted));
        assert!(!task.cancel());
    }
}
