use std::sync::{Arc, Mutex};

use agentor_core::Session;
use agentor_model::{
    AssistantMessage, CancellationToken, FinishReason, Message, ModelEvent, ModelProvider,
    ModelRequest, ModelResponse, ModelStream,
};
use agentor_runtime::session_store::SessionTape;
use agentor_tools::Workspace;
use futures_util::{poll, stream};
use tokio::sync::oneshot;

use super::*;
use crate::tools::{self, fixture_tape};

struct SummaryProvider(Mutex<Option<oneshot::Receiver<&'static str>>>);

impl ModelProvider for SummaryProvider {
    fn stream(&self, _: ModelRequest, _: CancellationToken) -> ModelStream {
        let response = self.0.lock().unwrap().take().unwrap();
        Box::pin(stream::once(async move {
            Ok(ModelEvent::Completed(ModelResponse {
                message: AssistantMessage {
                    content: Some(response.await.unwrap().into()),
                    tool_calls: vec![],
                    continuation: None,
                },
                finish_reason: FinishReason::Stop,
                usage: None,
            }))
        }))
    }
}

fn setup() -> (
    SessionHandle,
    SessionTape,
    tempfile::TempDir,
    oneshot::Sender<&'static str>,
) {
    let (send, receive) = oneshot::channel();
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    tools::save_dialogue(
        directory.path(),
        &[
            Message::User {
                content: "request".into(),
            },
            Message::Assistant(AssistantMessage {
                content: Some("response".into()),
                tool_calls: vec![],
                continuation: None,
            }),
        ],
    );
    let session = SessionHandle::from_parts(
        Session::new("fixture".into(), String::new(), vec![]),
        Arc::new(SummaryProvider(Mutex::new(Some(receive)))),
        workspace,
        tools::read_only_policy(),
        tools::Editing::default(),
        Some(fixture_tape(directory.path())),
        None,
    )
    .unwrap();
    let tape = fixture_tape(directory.path());
    (session, tape, directory, send)
}

#[tokio::test]
async fn wait_displays_completion_and_leaves_summary_available_for_install() {
    let (session, tape, _directory, send) = setup();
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
    assert!(tape.restore().unwrap().compaction.is_none());
    assert!(session.install_compaction(key).unwrap().is_some());
    let saved = tape.restore().unwrap().compaction.unwrap();
    assert_eq!(saved.summary, summary);
}

#[tokio::test]
async fn wait_displays_failure_for_a_finished_task() {
    let (session, tape, _directory, send) = setup();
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
    assert!(tape.restore().unwrap().compaction.is_none());
}

#[tokio::test]
async fn wait_rejects_missing_invalid_and_noncurrent_ids() {
    let (session, _tape, _directory, _send) = setup();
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
