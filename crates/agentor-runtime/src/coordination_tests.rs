use std::time::Duration;

use agentor_core::Session;
use agentor_model::{
    AssistantMessage, FinishReason, ModelEvent, ModelProvider, ModelRequest, ModelResponse,
    ModelStream, ToolCall,
};
use agentor_protocol::DialogueMessage;
use tokio::sync::{mpsc, oneshot};

use std::sync::Arc;

use agentor_core::PermissionMode;
use agentor_model::ImageRef;
use agentor_protocol::SessionPhase;
use agentor_team::{
    AgentHandle, Coordination, CoordinationError, WorkerSelection,
    coordination::{coding, testing::ManagedKickoff},
    host::{PreparedSession, PreparedSetup},
};

use crate::{Runtime, SessionCommand, SessionInstanceId, team::AgentInstanceId};

const TIMEOUT: Duration = Duration::from_secs(5);

struct ControlledModel(mpsc::UnboundedSender<oneshot::Sender<ModelResponse>>);

impl ModelProvider for ControlledModel {
    fn stream(&self, _: ModelRequest, _: crate::CancellationToken) -> ModelStream {
        let (reply, wait) = oneshot::channel();
        self.0.send(reply).unwrap();
        Box::pin(futures_util::stream::once(async move {
            Ok(ModelEvent::Completed(wait.await.unwrap()))
        }))
    }
}

fn reply(text: &str) -> ModelResponse {
    ModelResponse {
        message: AssistantMessage {
            content: Some(text.into()),
            tool_calls: vec![],
            continuation: None,
        },
        finish_reason: FinishReason::Stop,
        usage: None,
    }
}

fn question() -> ModelResponse {
    ModelResponse {
        message: AssistantMessage {
            content: None,
            tool_calls: vec![ToolCall {
                id: "ask".into(),
                name: "question".into(),
                arguments: [("question".into(), "Continue?".into())]
                    .into_iter()
                    .collect(),
            }],
            continuation: None,
        },
        finish_reason: FinishReason::ToolCalls,
        usage: None,
    }
}

fn open_worker(
    coordination: &Coordination,
    directory: &std::path::Path,
    id: &AgentInstanceId,
    kickoff: Option<ManagedKickoff<'_>>,
) -> (
    SessionInstanceId,
    mpsc::UnboundedReceiver<oneshot::Sender<ModelResponse>>,
) {
    let (calls, incoming) = mpsc::unbounded_channel();
    let policy = crate::read_only_policy();
    coordination
        .testing_open_managed(
            id.clone(),
            None,
            None,
            kickoff,
            |runtime, team, member, key, _tape| {
                let setup = crate::Setup {
                    session: Session::new("fixture".into(), "instructions".into(), vec![]),
                    provider: Arc::new(ControlledModel(calls)),
                    workspace: crate::Workspace::new(directory).unwrap(),
                    root: agentor_workspace::WorkspaceRoot::new(directory).unwrap(),
                    editing: Default::default(),
                    web_search: Default::default(),
                    origin: Default::default(),
                    skill_home: None,
                    skill_directory: None,
                };
                // Лента владельца: воркеры пишут в ту же среду, что и координатор.
                AgentHandle::open_prepared(
                    runtime,
                    team,
                    member,
                    key,
                    PreparedSession {
                        setup: PreparedSetup::new(setup),
                        policy,
                        coding_project: None,
                        // Лента воркера проверяется отдельно (restore_from_tape и
                        // timeline_tests); координационные тесты работают без неё.
                        tape: None,
                    },
                )
            },
        )
        .unwrap();
    (
        coordination.agent_view(id).unwrap().state.instance_id,
        incoming,
    )
}

async fn next(
    calls: &mut mpsc::UnboundedReceiver<oneshot::Sender<ModelResponse>>,
) -> oneshot::Sender<ModelResponse> {
    tokio::time::timeout(TIMEOUT, calls.recv())
        .await
        .unwrap()
        .unwrap()
}

/// Лента владельца для тестов: среда в directory/environment, диалог
/// координатора привязан к рабочему корню (нужно coding-делегации).
fn fixture_owner_tape(directory: &std::path::Path) -> agentor_team::SessionTape {
    let environment = agentor_storage::EnvironmentRoot::at(directory.join("environment"));
    let mut store = environment.initialize().unwrap();
    store
        .create_project(
            agentor_storage::ProjectId::new("fixture").unwrap(),
            "Fixture",
            1,
        )
        .unwrap();
    store
        .register_workspace(
            &agentor_storage::ProjectId::new("fixture").unwrap(),
            agentor_storage::WorkspaceId::new("fixture-root").unwrap(),
            directory,
            1,
        )
        .unwrap();
    let conversation = agentor_storage::ConversationId::new("coord-owner").unwrap();
    store
        .create_conversation(
            conversation.clone(),
            agentor_storage::ConversationScope::Workspace {
                workspace: agentor_storage::WorkspaceId::new("fixture-root").unwrap(),
                git: agentor_storage::GitContext::None,
            },
            None,
            2,
        )
        .unwrap();
    agentor_team::SessionTape::new(agentor_team::SharedEnvironment::new(store), conversation)
}

fn send(text: &str) -> SessionCommand {
    SessionCommand::Send(text.into())
}

#[tokio::test]
async fn wakeup_tracks_worker_command_and_ignores_cancellation() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = Arc::new(Runtime::default());
    let id = AgentInstanceId("reader".into());
    let view = runtime.coordination();
    view.team().create("Inspect").unwrap();
    let (_, mut worker) = open_worker(&view, directory.path(), &id, None);
    let (calls, mut parent) = mpsc::unbounded_channel();
    let workspace = crate::Workspace::new(directory.path()).unwrap();
    let mut session = Session::new("fixture".into(), String::new(), vec![]);
    let mut dispatcher = crate::tools::Dispatcher::new(&workspace, crate::read_only_policy());
    dispatcher
        .attach_delegation(
            &mut session,
            None,
            Arc::new(runtime.coordination().model_delegate(None, None, None)),
        )
        .unwrap();
    let owner = crate::SessionHandle::restore(
        runtime,
        session,
        Arc::new(ControlledModel(calls)),
        workspace,
        dispatcher,
        None,
        None,
    )
    .unwrap();
    owner.enable_wakeup().unwrap();
    for cancel in [false, true] {
        view.start(&id, send("Inspect")).unwrap();
        let result = next(&mut worker).await;
        let turn = owner.send_message("Wait".into()).unwrap();
        let mut request = question();
        let tool = &mut request.message.tool_calls[0];
        tool.name = "session_yield".into();
        tool.arguments = [
            ("agent_id".into(), "reader".into()),
            ("reason".into(), "Review".into()),
        ]
        .into_iter()
        .collect();
        assert!(next(&mut parent).await.send(request).is_ok());
        tokio::time::timeout(TIMEOUT, turn.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(owner.pending_wakeup().is_some());
        if cancel {
            view.cancel(&id).await.unwrap();
        } else {
            assert!(result.send(reply("report")).is_ok());
        }
        tokio::time::timeout(TIMEOUT, owner.wait_wakeup())
            .await
            .unwrap();
        if !cancel {
            let resumed = owner.try_submit_wakeup().unwrap();
            assert!(next(&mut parent).await.send(reply("done")).is_ok());
            resumed.wait().await.unwrap();
        }
        assert!(owner.pending_wakeup().is_none());
        assert!(owner.try_submit_wakeup().is_err());
    }
}

#[tokio::test]
async fn worker_queue_follows_kickoff_and_question_without_the_chat_view() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = Arc::new(Runtime::default());
    let id = AgentInstanceId("reader".into());
    let view = runtime
        .coordination()
        .with_tape(Some(fixture_owner_tape(directory.path())));
    view.team().create("Inspect").unwrap();
    let (instance, mut calls) = open_worker(
        &view,
        directory.path(),
        &id,
        Some(ManagedKickoff {
            text: "kickoff".into(),
            images: Vec::new(),
            scope: None,
            coding: None,
        }),
    );
    let kickoff = next(&mut calls).await;
    // Пауза очереди: новые сообщения не становятся steering активного хода,
    // а ждут своей очереди в роли «Next».
    view.testing_agents().unwrap()[&id]
        .handle
        .session()
        .pause_queued_input(true)
        .unwrap();
    for text in ["edit me", "remove me", "last"] {
        view.send_agent(&id, instance, send(text)).unwrap();
    }
    let rows = view.agent_queue(&id, instance).unwrap();
    assert_eq!(
        rows.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(),
        ["edit me", "remove me", "last"]
    );
    assert!(matches!(
        view.change_agent_queue(&id, instance, rows[0].0, Some("  ".into())),
        Err(CoordinationError::EmptyWorkerMessage)
    ));
    view.change_agent_queue(&id, instance, rows[0].0, Some("edited first".into()))
        .unwrap();
    view.change_agent_queue(&id, instance, rows[1].0, None)
        .unwrap();
    drop(view);

    assert!(kickoff.send(question()).is_ok());
    let parent = runtime.coordination();
    let status = tokio::time::timeout(TIMEOUT, parent.wait(&id))
        .await
        .unwrap()
        .unwrap();
    let SessionPhase::WaitingForAnswer(question) = status.phase else {
        panic!("expected saved question")
    };
    assert!(calls.try_recv().is_err());
    assert_eq!(parent.agent_queue(&id, instance).unwrap().len(), 2);
    parent.answer(&id, question.id, "yes").unwrap();
    assert!(
        next(&mut calls)
            .await
            .send(reply("accepted answer"))
            .is_ok()
    );
    let promoted = next(&mut calls).await;
    assert_eq!(
        parent.agent_queue(&id, instance).unwrap(),
        vec![rows[2].clone()]
    );
    assert!(matches!(
        parent.change_agent_queue(&id, instance, rows[0].0, None),
        Err(CoordinationError::UnknownWorkerMessage(_))
    ));
    assert!(promoted.send(reply("first reply")).is_ok());
    let last = next(&mut calls).await;
    assert!(parent.agent_queue(&id, instance).unwrap().is_empty());
    assert!(last.send(reply("last reply")).is_ok());
    tokio::time::timeout(TIMEOUT, parent.wait(&id))
        .await
        .unwrap()
        .unwrap();
    let history = parent.agent_transcript(&id).unwrap().messages();
    assert_eq!(
        history
            .iter()
            .filter_map(|message| match message {
                DialogueMessage::User(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        ["kickoff", "edited first", "last"]
    );
}

#[tokio::test]
async fn stale_identity_and_invalid_input_do_not_mutate_queue_or_receipt() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = Arc::new(Runtime::default());
    let coordination = runtime.coordination();
    coordination.team().create("Inspect").unwrap();
    let id = AgentInstanceId("reader".into());
    let (instance, mut calls) = open_worker(&coordination, directory.path(), &id, None);
    let stale = SessionInstanceId(instance.0.wrapping_add(1));
    coordination
        .send_agent(&id, instance, send("running"))
        .unwrap();
    let _model_call = next(&mut calls).await;
    coordination.testing_agents().unwrap()[&id]
        .handle
        .session()
        .pause_queued_input(true)
        .unwrap();
    let receipt = coordination.testing_agents().unwrap()[&id]
        .turn
        .as_ref()
        .unwrap()
        .id;
    assert!(matches!(
        coordination.send_agent(&id, stale, send("stale")),
        Err(CoordinationError::StaleAgentSession)
    ));
    assert!(matches!(
        coordination.agent_queue(&id, stale),
        Err(CoordinationError::StaleAgentSession)
    ));
    assert!(matches!(
        coordination.send_agent(&id, instance, SessionCommand::Resume),
        Err(CoordinationError::InvalidWorkerMessage)
    ));
    let image = ImageRef {
        render_edge: None,
        digest: "fixture".into(),
        mime: "image/png".into(),
        width: 1,
        height: 1,
    };
    coordination
        .send_agent(
            &id,
            instance,
            SessionCommand::SendImages {
                text: "caption".into(),
                images: vec![image.clone()],
            },
        )
        .unwrap();
    let rows = coordination.agent_queue(&id, instance).unwrap();
    let [(sequence, _, 1)] = rows.as_slice() else {
        panic!("expected one attachment")
    };
    assert!(matches!(
        coordination.change_agent_queue(&id, stale, *sequence, None),
        Err(CoordinationError::StaleAgentSession)
    ));
    coordination
        .change_agent_queue(&id, instance, *sequence, Some(String::new()))
        .unwrap();
    {
        let agents = coordination.testing_agents().unwrap();
        assert_eq!(agents[&id].turn.as_ref().unwrap().id, receipt);
        assert_eq!(agents[&id].queue.waiting[0].message.images, [image]);
    }
    tokio::time::timeout(TIMEOUT, coordination.cancel(&id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        coordination.agent_queue(&id, instance).unwrap(),
        [(*sequence, String::new(), 1)]
    );
    assert!(calls.try_recv().is_err());
}

#[tokio::test]
async fn late_guidance_promotes_with_its_attachment_before_the_next_message() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = Arc::new(Runtime::default());
    let view = runtime
        .coordination()
        .with_tape(Some(fixture_owner_tape(directory.path())));
    view.team().create("Inspect").unwrap();
    let id = AgentInstanceId("reader".into());
    let (instance, mut calls) = open_worker(&view, directory.path(), &id, None);
    view.send_agent(&id, instance, send("first")).unwrap();
    let first = next(&mut calls).await;
    let image = crate::media::MediaStore::new(&directory.path().canonicalize().unwrap())
        .rgba(1, 1, vec![255; 4])
        .unwrap();
    view.send_agent(
        &id,
        instance,
        SessionCommand::SendImages {
            text: "photo".into(),
            images: vec![image.clone()],
        },
    )
    .unwrap();
    view.send_agent(&id, instance, send("plain")).unwrap();
    let pending = view.agent_view(&id).unwrap().pending;
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[0].images, std::slice::from_ref(&image));
    assert!(pending[1].images.is_empty());
    assert!(first.send(reply("done")).is_ok());
    let second = next(&mut calls).await;
    assert!(view.agent_transcript(&id).unwrap().messages().iter().any(|message| matches!(message,
        DialogueMessage::UserMedia { text, images } if text == "photo" && images == std::slice::from_ref(&image)
    )));
    assert!(second.send(reply("seen photo")).is_ok());
    tokio::time::timeout(TIMEOUT, view.wait(&id))
        .await
        .unwrap()
        .unwrap();
    let transcript = view.agent_transcript(&id).unwrap().messages();
    let messages: Vec<_> = transcript
        .iter()
        .filter_map(|message| match message {
            DialogueMessage::User(text) | DialogueMessage::UserMedia { text, .. } => {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(messages, ["first", "photo", "plain"]);
    assert!(view.agent_view(&id).unwrap().pending.is_empty());
}

#[tokio::test]
async fn coding_workers_reject_chat_messages_before_queue_admission() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = Arc::new(Runtime::default());
    let coordination = runtime.coordination();
    let workspace = crate::Workspace::new(directory.path()).unwrap();
    let owner_tape = fixture_owner_tape(directory.path());
    let scope = agentor_team::ExternalActions::new(owner_tape.clone());
    let team = coordination.team();
    team.create("Implement").unwrap();
    let team = team.shared_team().unwrap();
    let item = crate::team::WorkItemId("implement".into());
    team.add_required_work_item(
        crate::team::WorkItemSpec {
            id: item.clone(),
            expected_result: "Change the fixture".into(),
            dependencies: Default::default(),
        },
        crate::team::WorkRequirement::Implementation,
    )
    .unwrap();
    std::fs::write(directory.path().join("fixture.txt"), "fixture").unwrap();
    let id = AgentInstanceId("coder".into());
    let home = tempfile::tempdir().unwrap();
    let coding = coding::CodingWork::prepare(
        team,
        &workspace,
        crate::read_only_policy()
            .with_mode(PermissionMode::ReadWrite)
            .with_workspace_trust(crate::WorkspaceTrust::Trusted),
        item,
        vec!["fixture.txt".into()],
        &scope,
        coding::WorkerLaunch {
            id: &id,
            selection: &WorkerSelection {
                profile: None,
                model: "fixture".into(),
            },
            home: Some(home.path()),
        },
    )
    .unwrap();
    let (instance, mut calls) = open_worker(&coordination, coding.checkout(), &id, None);
    coordination
        .testing_agents()
        .unwrap()
        .get_mut(&id)
        .unwrap()
        .coding = Some(coding);
    let error = coordination
        .send_agent(&id, instance, send("free-text follow-up"))
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("start a new work item for coding follow-up")
    );
    assert!(coordination.agent_queue(&id, instance).unwrap().is_empty());
    assert!(calls.try_recv().is_err());
}
