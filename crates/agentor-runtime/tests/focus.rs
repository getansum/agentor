//! Exercise the same public API a second application view would use.
use agentor_runtime::{
    BootstrapOptions, PermissionMode, RuntimeError,
    application::{EnvironmentRoot, MemoryOptions, SessionServices, environment_at},
    interactive::InteractiveSessions,
    memory::{MemoryId, MemoryScope, ScopeId},
    read_only_policy,
    workflow::{WorkflowCommand, WorkflowResponse},
};
use std::{error::Error, fs, path::Path};

#[test]
fn reopens_team_with_its_board_and_unread_mail_without_replaying_work() -> Result<(), Box<dyn Error>>
{
    use agentor_runtime::team::{
        AgentInstanceId, DirectMessage, WorkItemId, WorkItemSpec, WorkOutcome,
    };
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::write(
        root.join("config.toml"),
        "[defaults]\nmodel='fixture/default'\n[providers.fixture]\ntype='openai-compatible'\nbase_url='http://127.0.0.1:1/v1'\napi_key='fixture'\n[providers.fixture.models.default]\nid='local'",
    )?;
    let options = || BootstrapOptions {
        directory: root,
        home: None,
        config_path: Some(Path::new("config.toml")),
        profile: None,
        policy: read_only_policy(),
    };
    let services = || SessionServices {
        environment: environment_at(EnvironmentRoot::at(root.join("environment"))).ok(),
        ..SessionServices::default()
    };
    let open = || InteractiveSessions::open(options(), services(), None);
    let (manager, session) = open()?;
    session
        .session
        .create_team("Review", None, Some("config.toml".into()), None)?;
    session.session.set_goal("Find issue")?;
    let team = session.session.coordination().team();
    let member = AgentInstanceId("reader".into());
    session
        .session
        .coordination()
        .open(member.clone(), options(), None)?;
    let id = WorkItemId("review".into());
    team.add(WorkItemSpec {
        id: id.clone(),
        expected_result: "Find issue".into(),
        dependencies: Default::default(),
    })?;
    team.assign(&id, &member)?;
    team.finish(
        id.clone(),
        WorkOutcome::Completed,
        Some(&member),
        "Issue found",
    )?;
    team.send(DirectMessage {
        from: AgentInstanceId("local".into()),
        to: member.clone(),
        body: "Check follow-up".into(),
    })?;
    let pending = WorkItemId("pending".into());
    team.add(WorkItemSpec {
        id: pending.clone(),
        expected_result: "Check follow-up".into(),
        dependencies: [id.clone()].into_iter().collect(),
    })?;
    team.assign(&pending, &member)?;
    let (_, stale) = open()?;
    session
        .session
        .set_goal("Find issue and verify correction")?;
    drop(manager);
    drop(session);

    let (_, restored) = open()?;
    let coordination = restored.session.coordination();
    let restored = coordination.team();
    assert_eq!(
        restored.item(&id)?.finish_note.as_deref(),
        Some("Issue found")
    );
    assert_eq!(restored.item(&id)?.item.goal.unwrap().revision, 1);
    assert!(matches!(
        restored.finish(pending, WorkOutcome::Completed, Some(&member), "Too late"),
        Err(agentor_runtime::team::LocalTeamError::Team(
            agentor_runtime::team::TeamError::StaleWorkItem(_)
        ))
    ));
    let agents = coordination.list()?;
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].member.instance_id, member);
    assert_eq!(agents[0].phase, agentor_protocol::SessionPhase::Idle);
    assert_eq!(
        restored
            .receive(&member)?
            .map(|message| message.body)
            .as_deref(),
        Some("Check follow-up")
    );
    assert!(
        stale
            .session
            .coordination()
            .team()
            .receive(&member)
            .is_err()
    );
    coordination.close(&member)?;
    let (_, newest) = open()?;
    let newest = newest.session.coordination();
    assert!(newest.team().peek(&member)?.is_none());
    assert!(newest.list()?.is_empty(), "closed workers stay closed");
    Ok(())
}

#[tokio::test]
async fn switching_focus_preserves_the_original_workflow_and_task() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::write(
        root.join("config.toml"),
        r#"
[defaults]
model = 'fixture/default'
[providers.fixture]
type = 'openai-compatible'
base_url = 'http://127.0.0.1:1/v1'
api_key = 'fixture'
[providers.fixture.models.default]
id = 'local'
"#,
    )?;
    let path = Path::new("review.toml");
    fs::write(
        root.join(path),
        r#"
[workflow]
name = 'Review'
[[steps]]
id = 'inspect'
agent = 'reader'
prompt = 'Inspect'
"#,
    )?;
    let (mut manager, first) = InteractiveSessions::open(
        BootstrapOptions {
            directory: root,
            home: None,
            config_path: Some(Path::new("config.toml")),
            profile: None,
            policy: read_only_policy(),
        },
        SessionServices {
            memory: Some(MemoryOptions {
                database: root.join("memory.sqlite"),
                scope: MemoryScope::Project(ScopeId::new("review")?),
            }),
            session: Some(agentor_runtime::SessionId::new("first")?),
            environment: Some(environment_at(EnvironmentRoot::at(
                root.join("environment"),
            ))?),
            ..Default::default()
        },
        Some(PermissionMode::ReadOnly),
    )?;
    let number = manager.current().number;
    let note = MemoryId::new("note")?;
    first
        .memory
        .as_ref()
        .unwrap()
        .add(note.clone(), "Review tests".into())?;
    first
        .session
        .create_team("Review", None, Some("config.toml".into()), None)?;
    let instance = first.session.state().instance_id;
    first
        .session
        .workflow_command(WorkflowCommand::Open(path))?;
    let (key, task) = first.session.start_workflow_check(path.into())?;
    drop(first);
    let second = manager.create("Other", false)?;
    let other = manager.current().number;
    manager.change_mode(PermissionMode::ReadWrite)?;
    assert_ne!(second.session.state().instance_id, instance);
    assert!(!second.session.runtime().coordination().team().exists());
    assert_eq!(second.session.state().agent_id, None);
    assert!(second.session.list_tasks()?.is_empty());
    assert!(manager.delete(number).is_err());
    assert!(matches!(
        task.wait().await.as_ref(),
        agentor_runtime::tasks::TaskOutcome::Completed(_)
    ));
    let restored = manager.switch(number)?;
    assert_eq!(
        restored.session.permission_policy()?.mode(),
        PermissionMode::ReadOnly
    );
    assert_eq!(
        second.session.permission_policy()?.mode(),
        PermissionMode::ReadWrite
    );
    assert_eq!(restored.session.state().instance_id, instance);
    assert!(restored.session.workflow_task(key)?.is_some());
    assert!(
        matches!(restored.session.workflow_command(WorkflowCommand::Ready)?, WorkflowResponse::Ready(ids) if ids.len()==1)
    );
    let replacement = manager.change_model(None).await?;
    assert!(
        matches!(replacement.session.workflow_command(WorkflowCommand::Ready)?, WorkflowResponse::Ready(ids) if ids.len()==1),
        "the replacement continues the open run"
    );
    assert!(
        replacement
            .memory
            .as_ref()
            .unwrap()
            .preview(&note)?
            .is_some()
    );
    manager.delete(other)?;
    assert!(matches!(
        second.session.permission_policy(),
        Err(RuntimeError::Closed)
    ));
    assert_eq!(
        replacement.session.state().agent_id.as_deref(),
        Some("local")
    );
    assert!(matches!(
        restored.session.permission_policy(),
        Err(RuntimeError::Closed)
    ));
    Ok(())
}
