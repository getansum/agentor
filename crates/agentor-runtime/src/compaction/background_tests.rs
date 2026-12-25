use std::sync::Mutex;

use agentor_core::CompactionSnapshot;
use agentor_model::{
    AssistantMessage, CancellationToken, FinishReason, Message, ModelEvent, ModelRequest,
    ModelResponse, ModelStream,
};
use futures_util::stream;
use tokio::sync::oneshot;

use super::*;

fn completed(text: &str) -> ModelEvent {
    ModelEvent::Completed(ModelResponse {
        message: AssistantMessage {
            content: Some(text.into()),
            tool_calls: vec![],
            continuation: None,
        },
        finish_reason: FinishReason::Stop,
        usage: None,
    })
}

fn session() -> Session {
    let mut session = Session::new("fixture".into(), "session instructions".into(), vec![]);
    session
        .restore_history(vec![
            Message::User {
                content: "original request".into(),
            },
            Message::Assistant(AssistantMessage {
                content: Some("original response".into()),
                tool_calls: vec![],
                continuation: None,
            }),
        ])
        .unwrap();
    session
}

struct GatedSummarizer {
    channels: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
}

impl ModelProvider for GatedSummarizer {
    fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
        assert_eq!(request.model, "fixture");
        assert!(request.tools.is_empty());
        assert!(matches!(
            request.messages.as_slice(),
            [Message::User { content }] if content.contains("original request")
                && !content.contains("continued request")
        ));
        let (started, release) = self.channels.lock().unwrap().take().unwrap();
        started.send(()).unwrap();
        Box::pin(stream::once(async move {
            release.await.unwrap();
            Ok(completed("background summary"))
        }))
    }
}

fn gated_tasks() -> (CompactionTasks, oneshot::Receiver<()>, oneshot::Sender<()>) {
    let (started, observe_start) = oneshot::channel();
    let (allow_finish, release) = oneshot::channel();
    let tasks = CompactionTasks::new(
        Path::new("fixture"),
        TaskOwner::Session("fixture".into()),
        Arc::new(GatedSummarizer {
            channels: Mutex::new(Some((started, release))),
        }),
    );
    (tasks, observe_start, allow_finish)
}

#[tokio::test]
async fn installs_only_on_request_and_preserves_turn_appended_while_running() {
    struct Continuation;

    impl ModelProvider for Continuation {
        fn stream(&self, _: ModelRequest, _: CancellationToken) -> ModelStream {
            Box::pin(stream::iter([Ok(completed("continued response"))]))
        }
    }

    let (mut tasks, started, release) = gated_tasks();
    let mut session = session();
    assert!(tasks.current().is_none());
    let task = tasks.start(&session, NonZeroUsize::MIN).unwrap();
    started.await.unwrap();
    assert_eq!(tasks.current().unwrap().id(), task.id());
    assert!(matches!(
        tasks.start(&session, NonZeroUsize::MIN),
        Err(CompactionStartError::Busy(id)) if id == task.id()
    ));
    assert!(matches!(
        tasks.install_local(task.id(), &mut session),
        Err(CompactionInstallError::Pending(id)) if id == task.id()
    ));
    session.start_turn("continued request".into()).unwrap();
    session
        .step(&Continuation, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();

    release.send(()).unwrap();
    assert!(matches!(
        task.wait().await.as_ref(),
        TaskOutcome::Completed(_)
    ));
    assert!(session.compaction_snapshot().is_none());
    let history = session.history().unwrap().to_vec();
    tasks.install_local(task.id(), &mut session).unwrap();
    assert_eq!(
        session.compaction_snapshot().unwrap(),
        CompactionSnapshot {
            covered_messages: 2,
            summary: "background summary".into(),
        }
    );
    assert!(session.history().unwrap() == history);
    assert!(matches!(
        tasks.install_local(task.id(), &mut session),
        Err(CompactionInstallError::NoSummary(id)) if id == task.id()
    ));
}

#[tokio::test]
async fn stale_result_does_not_replace_the_newer_summary() {
    let (mut tasks, started, release) = gated_tasks();
    let mut session = session();
    let task = tasks.start(&session, NonZeroUsize::MIN).unwrap();
    started.await.unwrap();

    let newer = CompactionSnapshot {
        covered_messages: 2,
        summary: "newer summary".into(),
    };
    let candidate = session.prepare_compaction(1).unwrap();
    session
        .install_compaction(candidate, newer.summary.clone())
        .unwrap();
    release.send(()).unwrap();
    assert!(matches!(
        task.wait().await.as_ref(),
        TaskOutcome::Completed(_)
    ));

    assert!(matches!(
        tasks.install_local(task.id(), &mut session),
        Err(CompactionInstallError::Session(
            SessionError::StaleCompactionCandidate
        ))
    ));
    assert_eq!(session.compaction_snapshot(), Some(newer));
}

#[tokio::test]
async fn dropping_controller_cancels_an_active_request() {
    let (mut tasks, started, _release) = gated_tasks();
    let session = session();
    let task = tasks.start(&session, NonZeroUsize::MIN).unwrap();
    started.await.unwrap();

    drop(tasks);

    assert!(matches!(task.wait().await.as_ref(), TaskOutcome::Cancelled));
    assert!(session.compaction_snapshot().is_none());
}
