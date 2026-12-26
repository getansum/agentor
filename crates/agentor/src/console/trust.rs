use std::{error::Error, io::Write};

use agentor_protocol::{TrustCommand, TrustScope};
#[cfg(test)]
use agentor_runtime::{PermissionMode, WorkspaceTrust};
use agentor_runtime::{
    RuntimeError, SessionHandle, Workspace, interactive::InteractiveSessions, operator_commands,
};
use agentor_tui::{PromptInput, TerminalEvent, TerminalRenderer};

pub(super) fn show(
    session: &SessionHandle,
    manager: Option<&InteractiveSessions>,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let policy = match session.permission_policy() {
        Err(RuntimeError::Busy) => {
            TerminalRenderer::new(output).render(TerminalEvent::Result(
                "Session busy. Check /trust when this turn finishes.",
            ))?;
            return Ok(());
        }
        result => result?,
    };
    show_policy(policy, manager, output)?;
    Ok(())
}

pub(super) fn show_policy(
    policy: agentor_runtime::PermissionPolicy,
    manager: Option<&InteractiveSessions>,
    output: &mut impl Write,
) -> std::io::Result<()> {
    let status = operator_commands::trust_status(policy, manager);
    TerminalRenderer::new(output).render(TerminalEvent::Result(&status))?;
    Ok(())
}

pub(super) fn handle(
    argument: &str,
    session: &SessionHandle,
    workspace: &Workspace,
    database: Option<&std::path::Path>,
    manager: Option<&mut InteractiveSessions>,
    input: &mut impl PromptInput,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let TrustCommand::Grant(scope) = TrustCommand::parse(argument)? else {
        return show(session, manager.as_deref(), output);
    };
    let policy = session.permission_policy()?;
    if !operator_commands::needs_trust_grant(policy, manager.as_deref(), scope)? {
        return show_policy(policy, manager.as_deref(), output).map_err(Into::into);
    }
    let persistent = scope == TrustScope::Workspace;
    let manager = manager.ok_or("Trust requires an interactive session")?;
    if !input.is_interactive() {
        return Err("Trust requires confirmation in an interactive terminal".into());
    }
    let database = if persistent {
        Some(database.ok_or("No user home available. Specify --trust-db PATH.")?)
    } else {
        None
    };
    let scope = if let Some(path) = database {
        format!(
            "for all conversations and future launches (saved in {})",
            path.display()
        )
    } else {
        format!("for session #{} until exit", manager.current().number)
    };
    let prompt = format!(
        "Trust {:?} {scope}? Git filters, configured services and coding workers may execute project code. Mode stays {}. Type yes to trust.",
        workspace.root(),
        super::mode::name(policy.mode())
    );
    if !super::confirm(input, output, &prompt)? {
        TerminalRenderer::new(output).render(TerminalEvent::Result("Trust unchanged."))?;
        return Ok(());
    }
    if let Some(path) = database {
        manager.trust_workspace(path)?;
    } else {
        manager.trust_session()?;
    }
    show(session, Some(manager), output)?;
    TerminalRenderer::new(output).render(TerminalEvent::Result(if persistent {
        "Workspace trust saved. No previous action was replayed."
    } else {
        "Session only. Send a new message to retry; no previous action was replayed."
    }))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_runtime::{BootstrapOptions, application::SessionServices, read_only_policy};
    use agentor_tui::PromptLine;
    use std::{io, path::Path};

    struct Terminal(Option<PromptLine>);

    impl PromptInput for Terminal {
        fn is_interactive(&self) -> bool {
            true
        }

        fn read_prompt(
            &mut self,
            _: &mut impl Write,
            _: &str,
            remember: bool,
        ) -> io::Result<PromptLine> {
            assert!(!remember);
            Ok(self.0.take().expect("unexpected confirmation"))
        }
    }

    fn fixture() -> io::Result<tempfile::TempDir> {
        let dir = tempfile::tempdir()?;
        std::fs::write(
            dir.path().join("config.toml"),
            "[defaults]\nmodel='fixture/default'\n[providers.fixture]\ntype='openai-compatible'\nbase_url='http://127.0.0.1:1/v1'\napi_key='fixture'\n[providers.fixture.models.default]\nid='local'",
        )?;
        Ok(dir)
    }

    #[test]
    fn unknown_trust_target_does_not_prompt() -> Result<(), Box<dyn Error>> {
        let dir = fixture()?;
        let (mut manager, view) = InteractiveSessions::open(
            BootstrapOptions {
                directory: dir.path(),
                home: Some(dir.path()),
                config_path: Some(Path::new("config.toml")),
                profile: None,
                policy: read_only_policy(),
            },
            SessionServices {
                environment: Some(crate::tools::fixture_environment(dir.path())),
                ..SessionServices::default()
            },
            None,
        )?;
        let mut out = Vec::new();
        let error = handle(
            "checks",
            &view.session,
            &view.workspace,
            None,
            Some(&mut manager),
            &mut Terminal(None),
            &mut out,
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Usage: /trust [status|session|workspace]"
        );
        assert!(out.is_empty());
        Ok(())
    }

    #[test]
    fn workspace_grant_promotes_session_and_respects_concurrent_refusal()
    -> Result<(), Box<dyn Error>> {
        use agentor_runtime::application::{
            WorkspaceTrustDecision, set_workspace_trust, workspace_trust,
        };
        let dir = fixture()?;
        let home = tempfile::tempdir()?;
        let db = home.path().join(".config/agentor/trust.sqlite3");
        let (mut manager, view) = InteractiveSessions::open(
            BootstrapOptions {
                directory: dir.path(),
                home: Some(home.path()),
                config_path: Some(Path::new("config.toml")),
                profile: None,
                policy: read_only_policy(),
            },
            SessionServices {
                environment: Some(crate::tools::fixture_environment(dir.path())),
                ..SessionServices::default()
            },
            Some(PermissionMode::ReadOnly),
        )?;
        let first = manager.current().number;
        let other = manager.create("other", false)?;
        let second = manager.current().number;
        manager.switch(first)?;
        let grant = |manager: &mut InteractiveSessions, answer: &str| {
            handle(
                "workspace",
                &view.session,
                &view.workspace,
                Some(&db),
                Some(manager),
                &mut Terminal(Some(PromptLine::Submitted(answer.into()))),
                &mut io::sink(),
            )
        };
        grant(&mut manager, "no\n")?;
        assert!(!db.exists());
        assert!(manager.trust_workspace(home.path()).is_err());
        assert_eq!(view.session.permission_policy()?, read_only_policy());
        manager.trust_session()?;
        grant(&mut manager, "yes\n")?;
        assert_eq!(workspace_trust(dir.path(), &db)?, WorkspaceTrust::Trusted);
        assert_eq!(
            workspace_trust(home.path(), &db)?,
            WorkspaceTrust::Undecided
        );
        let trusted = read_only_policy().with_workspace_trust(WorkspaceTrust::Trusted);
        assert_eq!(
            manager.switch(second)?.session.permission_policy()?,
            trusted
        );
        assert_eq!(
            manager.create("new", false)?.session.permission_policy()?,
            trusted
        );
        drop((manager, other, view));
        let (mut manager, view) = InteractiveSessions::open(
            BootstrapOptions {
                directory: dir.path(),
                home: Some(home.path()),
                config_path: Some(Path::new("config.toml")),
                profile: None,
                policy: read_only_policy(),
            },
            SessionServices {
                environment: Some(crate::tools::fixture_environment(dir.path())),
                ..SessionServices::default()
            },
            None,
        )?;
        set_workspace_trust(dir.path(), &db, WorkspaceTrustDecision::Untrusted)?;
        assert!(manager.trust_workspace(&db).is_err());
        assert_eq!(workspace_trust(dir.path(), &db)?, WorkspaceTrust::Untrusted);
        assert_eq!(view.session.permission_policy()?, read_only_policy());
        Ok(())
    }

    #[tokio::test]
    async fn trust_requires_operator_and_stays_with_live_conversation() -> Result<(), Box<dyn Error>>
    {
        let dir = fixture()?;
        let open = |trust| {
            InteractiveSessions::open(
                BootstrapOptions {
                    directory: dir.path(),
                    home: Some(dir.path()),
                    config_path: Some(Path::new("config.toml")),
                    profile: None,
                    policy: read_only_policy().with_workspace_trust(trust),
                },
                SessionServices {
                    environment: Some(crate::tools::fixture_environment(dir.path())),
                    ..SessionServices::default()
                },
                Some(PermissionMode::ReadOnly),
            )
        };
        let (mut manager, view) = open(WorkspaceTrust::Undecided)?;
        let number = manager.current().number;
        let mut out = Vec::new();
        let command =
            |manager: &mut InteractiveSessions, input: &mut Terminal, output: &mut Vec<u8>| {
                handle(
                    "session",
                    &view.session,
                    &view.workspace,
                    None,
                    Some(manager),
                    input,
                    output,
                )
            };
        assert!(
            handle(
                "session",
                &view.session,
                &view.workspace,
                None,
                Some(&mut manager),
                &mut io::Cursor::new("yes\n"),
                &mut out
            )
            .is_err()
        );
        for answer in [
            PromptLine::Interrupted,
            PromptLine::Eof,
            PromptLine::Submitted("no\n".into()),
        ] {
            command(&mut manager, &mut Terminal(Some(answer)), &mut out)?;
            assert_eq!(view.session.permission_policy()?, read_only_policy());
        }
        command(
            &mut manager,
            &mut Terminal(Some(PromptLine::Submitted("yes\n".into()))),
            &mut out,
        )?;
        let trusted = read_only_policy().with_workspace_trust(WorkspaceTrust::Trusted);
        assert_eq!(view.session.permission_policy()?, trusted);
        assert!(String::from_utf8(out)?.contains("coding needs write access"));
        let fork = manager.create("fork", true)?;
        assert_eq!(fork.session.permission_policy()?, read_only_policy());
        assert_eq!(
            manager.switch(number)?.session.permission_policy()?,
            trusted
        );
        assert_eq!(
            manager
                .change_model(None)
                .await?
                .session
                .permission_policy()?,
            trusted
        );
        drop((manager, fork, view));
        let (manager, view) = open(WorkspaceTrust::Undecided)?;
        assert_eq!(view.session.permission_policy()?, read_only_policy());
        drop((manager, view));
        let (mut manager, view) = open(WorkspaceTrust::Untrusted)?;
        assert!(manager.trust_session().is_err());
        assert_eq!(
            view.session.permission_policy()?.workspace_trust(),
            WorkspaceTrust::Untrusted
        );
        Ok(())
    }
}
