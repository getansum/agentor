use std::sync::{Arc, Mutex};

use agentor_core::Session;
use agentor_model::{
    AssistantMessage, CancellationToken, FinishReason, Message, ModelEvent, ModelProvider,
    ModelRequest, ModelResponse, ModelStream,
};
use agentor_tools::Workspace;
use agentor_workspace::WorkspaceRoot;
use futures_util::{poll, stream};
use tokio::sync::oneshot;

use super::*;
use crate::{journal::Journal, tools};

struct SummaryProvider(Mutex<Option<oneshot::Receiver<&'static str>>>);

impl ModelProvider for SummaryProvider {
    fn stream(&self, _: ModelRequest, _: CancellationToken) -> ModelStream {
        let response = self.0.lock().unwrap().take().unwrap();
        Box::pin(stream::once(async move {
            Ok(ModelEvent::Completed(ModelResponse {
                message: AssistantMessage {
                    content: Some(response.await.unwrap().into()),
                    tool_calls: vec![],
                },
                finish_reason: FinishReason::Stop,
                usage: None,
            }))
        }))
    }
}

fn setup() -> (
    SessionHandle,
    Journal,
    tempfile::TempDir,
    oneshot::Sender<&'static str>,
) {
    let (send, receive) = oneshot::channel();
    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let workspace = Workspace::new(&root).unwrap();
    let open_journal = || {
        Journal::open(
            directory.path().join("sessions.db"),
            "fixture",
            root.clone(),
        )
        .unwrap()
    };
    let mut session = Session::new("fixture".into(), String::new(), vec![]);
    session
        .restore_history(vec![
            Message::User {
                content: "request".into(),
            },
            Message::Assistant(AssistantMessage {
                content: Some("response".into()),
                tool_calls: vec![],
            }),
        ])
        .unwrap();
    let session = SessionHandle::from_parts(
        session,
        Arc::new(SummaryProvider(Mutex::new(Some(receive)))),
        workspace,
        tools::read_only_policy(),
        tools::Editing::default(),
        Some(open_journal()),
        None,
    )
    .unwrap();
    (session, open_journal(), directory, send)
}

#[tokio::test]
async fn wait_displays_completion_and_leaves_summary_available_for_install() {
    let (session, journal, _directory, send) = setup();
    let (key, task) = session.start_compaction(NonZeroUsize::MIN).unwrap();
    let id = format!("#{}", task.id().0);
    let summary = "private summary text";
    let mut output = Vec::new();
    {
        let mut wait = std::pin::pin!(handle("/compact-wait", &id, &session, &mut output,));
        assert!(poll!(&mut wait).is_pending());
        send.send(summary).unwrap();
        assert!(wait.await.unwrap());
    }

    let line = String::from_utf8(output).unwrap();
    assert!(line.starts_with('─') && line.ends_with("─\n"));
    assert!(line.contains(&format!("Compaction {id} · Summary ready")));
    let mut restored = Session::new("fixture".into(), String::new(), vec![]);
    assert!(journal.restore(&mut restored).unwrap().is_none());
    assert!(restored.compaction_snapshot().is_none());
    assert!(session.install_compaction(key).unwrap().is_some());
    assert!(journal.restore(&mut restored).unwrap().is_none());
    assert_eq!(restored.compaction_snapshot().unwrap().summary, summary);
}

#[tokio::test]
async fn wait_displays_failure_for_a_finished_task() {
    let (session, journal, _directory, send) = setup();
    let (_, task) = session.start_compaction(NonZeroUsize::MIN).unwrap();
    send.send("").unwrap();
    task.wait().await;

    let id = task.id().0;
    let mut output = Vec::new();
    let handling = handle("/compact-wait", &id.to_string(), &session, &mut output)
        .await
        .unwrap();

    assert!(handling);
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains(&format!("Compaction #{id} · Failed")));
    assert!(output.ends_with("─\nError: compaction summary response is blank\n"));
    let mut restored = Session::new("fixture".into(), String::new(), vec![]);
    assert!(journal.restore(&mut restored).unwrap().is_none());
    assert!(restored.compaction_snapshot().is_none());
}

#[tokio::test]
async fn wait_rejects_missing_invalid_and_noncurrent_ids() {
    let (session, _journal, _directory, _send) = setup();
    let (_, task) = session.start_compaction(NonZeroUsize::MIN).unwrap();
    let other_id = (task.id().0 + 1).to_string();

    for (argument, error) in [
        ("", "Specify a compaction ID from /compact-status."),
        ("bad", "Specify a compaction ID from /compact-status."),
        (other_id.as_str(), "No current compaction with that ID."),
    ] {
        let mut output = Vec::new();
        let handling = handle("/compact-wait", argument, &session, &mut output)
            .await
            .unwrap();

        assert!(handling);
        assert_eq!(output, format!("Error: {error}\n").as_bytes());
    }
    assert!(task.snapshot().outcome.is_none());
}
