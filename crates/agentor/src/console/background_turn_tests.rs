use std::{io::Cursor, path::PathBuf, sync::Arc, time::Duration};

use agentor_core::{DeletionPolicy, PermissionMode, PermissionPolicy, Session, WorkspaceTrust};
use agentor_model::{
    AssistantMessage, Message, ModelEvent, ModelProvider, ModelRequest, ModelResponse, ModelStream,
    ToolCall,
};
use agentor_protocol::DialogueMessage;
use agentor_tui::{PromptLine, TurnAction};
use futures_util::{StreamExt, stream};
use tokio::sync::Notify;

use super::*;
use crate::{
    console::{foreground_turn, run_session, tests::handle_fixture},
    tools,
};
use agentor_runtime::{CancellationToken, Workspace};

struct AsksAfterOtherSessionResponds {
    started: Arc<Notify>,
    proceed: Arc<Notify>,
    release_process: Option<PathBuf>,
}

impl ModelProvider for AsksAfterOtherSessionResponds {
    fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
        let started = self.started.clone();
        let proceed = self.proceed.clone();
        let release = self.release_process.clone();
        Box::pin(
            stream::once(async move {
                let mut message = AssistantMessage {
                    content: None,
                    tool_calls: Vec::new(),
                    continuation: None,
                };
                let reason = match request.messages.as_slice() {
                    [Message::User { content }]
                        if content == "Background work" && release.is_some() =>
                    {
                        let script = process_script(release.as_deref().unwrap());
                        message.tool_calls.push(ToolCall {
                            id: "run".into(),
                            name: "shell".into(),
                            arguments: serde_json::from_value(
                                serde_json::json!({ "script": script }),
                            )
                            .unwrap(),
                        });
                        agentor_model::FinishReason::ToolCalls
                    }
                    [Message::User { content }] if content == "Background work" => {
                        started.notify_one();
                        proceed.notified().await;
                        message.tool_calls.push(question());
                        agentor_model::FinishReason::ToolCalls
                    }
                    [
                        Message::User { content },
                        Message::Assistant(_),
                        Message::Tool(process),
                    ] if content == "Background work" && release.is_some() => {
                        assert!(
                            process.content.contains("process-finished"),
                            "{}",
                            process.content
                        );
                        message.tool_calls.push(question());
                        agentor_model::FinishReason::ToolCalls
                    }
                    [Message::User { content }] if content == "Foreground work" => {
                        if let Some(release) = release {
                            std::fs::write(release, "continue").unwrap();
                        }
                        message.content = Some("Foreground result".into());
                        proceed.notify_one();
                        agentor_model::FinishReason::Stop
                    }
                    [Message::User { content }, rest @ .., Message::Tool(answer)]
                        if content == "Background work"
                            && matches!(rest.last(), Some(Message::Assistant(_))) =>
                    {
                        assert!(answer.content.contains("continue"));
                        message.content = Some("Background result".into());
                        agentor_model::FinishReason::Stop
                    }
                    _ => panic!("unexpected conversation"),
                };
                ModelResponse {
                    message,
                    finish_reason: reason,
                    usage: None,
                }
            })
            .flat_map(|response| {
                let delta = response
                    .message
                    .content
                    .clone()
                    .map(ModelEvent::TextDelta)
                    .map(Ok);
                stream::iter(
                    delta
                        .into_iter()
                        .chain([Ok(ModelEvent::Completed(response))]),
                )
            }),
        )
    }
}

/// A real child stays alive until the other dialogue releases it. Use absolute
/// filesystem paths on Windows rather than relying on PowerShell's provider cwd.
fn process_script(release: &std::path::Path) -> String {
    if cfg!(windows) {
        let literal = |path: &std::path::Path| path.to_str().unwrap().replace('\'', "''");
        let started = literal(&release.with_file_name("process-started"));
        let release = literal(release);
        format!(
            "$ErrorActionPreference = 'Stop'; [IO.File]::WriteAllText('{started}', '1'); while (-not [IO.File]::Exists('{release}')) {{ Start-Sleep -Milliseconds 50 }}; Write-Output process-finished"
        )
    } else {
        "touch process-started; while [ ! -f process-release ]; do sleep 0.05; done; echo process-finished".into()
    }
}

fn question() -> ToolCall {
    ToolCall {
        id: "q".into(),
        name: "question".into(),
        arguments: serde_json::from_value(serde_json::json!({
            "question": "Continue background work?",
            "options": [{"id": "continue", "label": "Continue"}],
        }))
        .unwrap(),
    }
}

#[tokio::test]
async fn routes_question_and_result_to_the_owner_of_a_background_submission() {
    check_question_and_result_routing(false, false).await;
}

#[tokio::test]
async fn routes_question_and_result_to_the_owner_of_a_detached_foreground_turn() {
    check_question_and_result_routing(true, false).await;
}

#[tokio::test]
async fn detached_confirmation_is_decided_once_from_another_dialogue() {
    check_question_and_result_routing(true, true).await;
}

struct DetachWhenRunning(PathBuf, bool);

impl PromptInput for DetachWhenRunning {
    fn is_interactive(&self) -> bool {
        true
    }

    fn poll_turn_action(&mut self) -> io::Result<Option<TurnAction>> {
        Ok(self.0.exists().then_some(TurnAction::Detach))
    }

    fn read_turn_confirmation(&mut self, _: &mut impl Write) -> io::Result<Option<PromptLine>> {
        Ok((!self.1).then(|| PromptLine::Submitted("yes\n".into())))
    }

    fn read_prompt(
        &mut self,
        _: &mut impl Write,
        prompt: &str,
        remember: bool,
    ) -> io::Result<PromptLine> {
        assert_eq!(prompt, "Confirm > ");
        assert!(!remember);
        Ok(PromptLine::Submitted("yes\n".into()))
    }
}

async fn check_question_and_result_routing(detach: bool, detach_at_confirmation: bool) {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let provider = Arc::new(AsksAfterOtherSessionResponds {
        started: Arc::new(Notify::new()),
        proceed: Arc::new(Notify::new()),
        release_process: detach.then(|| directory.path().join("process-release")),
    });
    let session = || {
        handle_fixture(
            Session::new(
                "fixture".into(),
                String::new(),
                tools::definitions().unwrap(),
            ),
            provider.clone(),
            &workspace,
        )
    };
    let owner = if detach {
        let policy = PermissionPolicy::new(
            PermissionMode::ReadWrite,
            DeletionPolicy::Deny,
            WorkspaceTrust::Undecided,
        );
        SessionHandle::from_parts(
            Session::new(
                "fixture".into(),
                String::new(),
                tools::definitions_for(policy, agentor_config::EditFormat::Exact).unwrap(),
            ),
            provider.clone(),
            workspace.clone(),
            policy,
            tools::Editing::default(),
            None,
            None,
        )
        .unwrap()
    } else {
        session()
    };
    let other = session();
    let owner_id = owner.instance_id();
    let other_id = other.instance_id();
    let notices = Notices::default();
    let mut turns = BackgroundTurns::new(notices.clone());
    let mut output = Vec::new();

    let mut stage = "starting the background turn";
    let result = tokio::time::timeout(Duration::from_secs(30), async {
        if detach {
            let mut renderer = TerminalRenderer::new(&mut output);
            let mut live = Some(
                foreground_turn::Live::start(
                    &owner,
                    SessionCommand::Send("Background work".into()),
                )
                .unwrap(),
            );
            stage = "waiting for the foreground turn to detach";
            let outcome = foreground_turn::drive(
                &owner,
                &mut live,
                &mut DetachWhenRunning(
                    directory.path().join("process-started"),
                    detach_at_confirmation,
                ),
                &mut renderer,
                std::future::pending(),
            )
            .await
            .unwrap();
            let foreground_turn::Outcome::Detached(receipt) = outcome else {
                panic!(
                    "the active foreground turn must detach: {}",
                    String::from_utf8_lossy(&output)
                );
            };
            turns
                .detach(&owner, (owner_id, Some(7)), receipt, &mut renderer)
                .unwrap();
        } else {
            turns
                .handle(
                    "start Background work",
                    &owner,
                    (owner_id, Some(7)),
                    &mut io::empty(),
                    &mut output,
                )
                .unwrap();
        }
        if !detach {
            provider.started.notified().await;
        }
        assert_eq!(owner.phase(), SessionPhase::Running);
        if detach_at_confirmation {
            assert!(!directory.path().join("process-started").exists());
            let request = owner.permissions().subscribe().snapshot().pop().unwrap();
            assert_eq!(request.owner, Some((owner_id, turns.entries[0].command())));
            stage = "waiting for the detached confirmation notice";
            let notice = loop {
                if let Some(notice) = notices.drain().pop() {
                    break notice;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            assert!(notice.starts_with("Turn #1 · session #7 · Runtime permission request"));
            let command = format!("permission {}", request.id.0);
            turns
                .handle(
                    &command,
                    &other,
                    (other_id, Some(8)),
                    &mut Cursor::new("yes\n"),
                    &mut output,
                )
                .unwrap();
            turns
                .handle(
                    &command,
                    &other,
                    (other_id, Some(8)),
                    &mut io::empty(),
                    &mut output,
                )
                .unwrap();
            assert!(
                String::from_utf8_lossy(&output)
                    .contains("Permission request is no longer pending")
            );
        }
        stage = "running the other dialogue";
        run_session(
            other.clone(),
            &workspace,
            "fixture",
            Cursor::new("Foreground work\n/exit\n"),
            &mut output,
            None,
        )
        .await
        .unwrap();

        stage = "waiting for the detached turn's question";
        (&mut turns.entries[0].observer).await.unwrap();
        assert!(turns.owns_question(owner_id, &owner.phase()));
        assert!(!turns.owns_question(other_id, &other.phase()));
        let [notice]: [String; 1] = notices.drain().try_into().unwrap();
        assert!(notice.starts_with("Turn #1 · session #7 · question #"));
        assert!(notice.ends_with("/question"));

        super::question::open(
            "",
            &other,
            vec![],
            &mut turns,
            &mut Cursor::new("1\n"),
            &mut output,
        )
        .unwrap();
        stage = "waiting for the detached turn's answer completion";
        (&mut turns.entries[0].observer).await.unwrap();
        assert_eq!(
            notices.drain(),
            ["Turn #1 · session #7 · completed · /turn show 1"]
        );
        turns
            .handle(
                "show 1",
                &other,
                (other_id, Some(8)),
                &mut io::empty(),
                &mut output,
            )
            .unwrap();
        let output = std::str::from_utf8(&output).unwrap();
        assert!(output.contains("Foreground result"));
        assert!(output.contains("Background result"));
        assert!(output.contains("Continue background work?"));
        assert_eq!(
            other.transcript().unwrap().messages(),
            [
                DialogueMessage::User("Foreground work".into()),
                DialogueMessage::Agent("Foreground result".into())
            ]
        );
        assert_eq!(
            owner.transcript().unwrap().messages(),
            [
                DialogueMessage::User("Background work".into()),
                DialogueMessage::Agent("Background result".into())
            ]
        );
    })
    .await;
    assert!(
        result.is_ok(),
        "timed out {stage} (process-started={}, process-release={}): {}",
        directory.path().join("process-started").exists(),
        directory.path().join("process-release").exists(),
        String::from_utf8_lossy(&output)
    );
}
