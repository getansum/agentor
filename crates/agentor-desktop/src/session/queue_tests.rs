use super::*;
use crate::conversation::QueueAction;

#[tokio::test]
async fn permission_mode_applies_and_persists_without_sending() -> Result<()> {
    use agentor_runtime::PermissionMode::{ReadOnly, ReadWrite};

    let project = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let root = project.path();
    let data = home.path();
    let config = data.join(".config/agentor");
    std::fs::create_dir_all(&config)?;
    std::fs::write(
        config.join("config.toml"),
        "[defaults]\nmodel='fixture/default'\n[providers.fixture]\ntype='openai-compatible'\nbase_url='http://127.0.0.1:1/v1'\ndiscovery=false\napi_key='fixture'\n[providers.fixture.models.default]\nid='local'",
    )?;
    let mut desktop = Project::open(root, Some(data))?;
    let first = desktop.sessions.current().number;
    assert_eq!(desktop.current.permission_policy()?.mode(), ReadWrite);
    let fresh = desktop.sessions.create("Fresh", false)?;
    assert_eq!(fresh.session.permission_policy()?.mode(), ReadWrite);
    desktop.current = desktop.sessions.switch(first)?.session;

    let (tx, _) = mpsc::channel(1);
    desktop.handle(Action::Mode(ReadOnly), &tx).await?;
    assert_eq!(desktop.current.permission_policy()?.mode(), ReadOnly);
    assert_eq!(desktop.selected_choices()?.mode, ReadOnly);
    assert!(desktop.current.transcript()?.is_empty());
    let fresh = desktop.sessions.create("After change", false)?;
    assert_eq!(fresh.session.permission_policy()?.mode(), ReadOnly);
    drop(desktop);

    let reopened = Project::launch(
        root,
        Some(data),
        test_environment(data)?,
        LaunchSession::Resume(first),
    )?;
    assert_eq!(reopened.current.permission_policy()?.mode(), ReadOnly);
    assert!(reopened.current.transcript()?.is_empty());
    Ok(())
}

#[tokio::test]
async fn desktop_follow_up_queue_survives_restart_with_stored_image() -> Result<()> {
    let project = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let config = home.path().join(".config/agentor");
    let data = home.path();
    let home = Some(data);
    std::fs::create_dir_all(&config)?;
    std::fs::write(
        config.join("config.toml"),
        "[defaults]\nmodel='fixture/default'\n[providers.fixture]\ntype='openai-compatible'\nbase_url='http://127.0.0.1:1/v1'\ndiscovery=false\napi_key='fixture'\n[providers.fixture.models.default]\nid='local'\nreasoning_efforts=['high']\nvision=true\n[agents.reviewer]\ninstructions='Review changes'\nmodel='fixture/default'",
    )?;
    let mut desktop = Project::open(project.path(), home)?;
    let number = desktop.sessions.current().number;
    let mut choices = desktop.applied_choices()?;
    choices.mode = agentor_runtime::PermissionMode::ReadWrite;
    choices.profile = Some("reviewer".into());
    choices.effort = Some(ReasoningEffort::High);
    desktop.selected.insert(number, choices.clone());
    // Simulate the adapter holding a live receipt, so Send must enter the FIFO.
    let (stop, _stopped) = oneshot::channel();
    desktop.turns.entry(number).or_default().insert(
        CommandId(1),
        Receipt {
            stop: Some(stop),
            preview: "active turn".into(),
            choices: choices.clone(),
            draft: None,
        },
    );
    let (tx, _rx) = mpsc::channel(1);
    let gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff\x21\xf9\x04\x01\x00\x00\x00\x00\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00\x3b";
    desktop
        .handle(
            Action::Send(
                "with image".into(),
                vec![Attachment::Clipboard(std::sync::Arc::from(gif.as_slice()))],
            ),
            &tx,
        )
        .await?;
    let file = project.path().join("document.txt");
    std::fs::write(&file, "private file content")?;
    desktop
        .handle(
            Action::Send("second".into(), vec![Attachment::File(file.clone())]),
            &tx,
        )
        .await?;
    let second_text = format!(
        "second\n\nAttached file (read using available tools): {}",
        serde_json::to_string(file.canonicalize()?.to_str().unwrap())?
    );
    let queued = desktop.sessions.desktop_follow_ups(number)?;
    let first = queued[0].id;
    let second = queued[1].id;
    let SessionCommand::SendImages { images, .. } = &queued[0].request else {
        panic!("image lost on enqueue")
    };
    let image = images[0].clone();
    desktop
        .handle(
            Action::Queue(QueueAction::Edit(
                number,
                QueueId::FollowUp(first),
                "edited".into(),
            )),
            &tx,
        )
        .await?;
    drop(desktop);

    let mut desktop = Project::launch(
        project.path(),
        home,
        test_environment(data)?,
        LaunchSession::Resume(number),
    )?;
    let (updates, state) = watch::channel(State::default());
    desktop.publish(&updates);
    assert!(!state.borrow().busy);
    assert_eq!(
        state
            .borrow()
            .activity
            .queued
            .iter()
            .map(|item| (item.id, item.text.as_str(), item.images))
            .collect::<Vec<_>>(),
        [
            (QueueId::FollowUp(first), "edited", 1),
            (QueueId::FollowUp(second), second_text.as_str(), 0)
        ]
    );
    assert!(
        state
            .borrow()
            .notice
            .as_deref()
            .is_some_and(|notice| notice.contains("/continue"))
    );
    assert!(desktop.current.transcript()?.is_empty());
    assert_eq!(desktop.media.load(&image)?, gif);
    let restored = desktop.sessions.next_desktop_follow_up(number)?.unwrap();
    assert_eq!(
        restored.request,
        SessionCommand::SendImages {
            text: "edited".into(),
            images: vec![image]
        }
    );
    assert_eq!(restored.choices, choices);
    desktop
        .handle(
            Action::Queue(QueueAction::Remove(number, QueueId::FollowUp(second))),
            &tx,
        )
        .await?;
    desktop
        .sessions
        .claim_desktop_follow_up(number, &restored)?;
    assert!(
        desktop
            .sessions
            .claim_desktop_follow_up(number, &restored)
            .is_err()
    );
    drop(desktop);

    let desktop = Project::launch(
        project.path(),
        home,
        test_environment(data)?,
        LaunchSession::Resume(number),
    )?;
    assert!(desktop.sessions.desktop_follow_ups(number)?.is_empty());
    Ok(())
}
