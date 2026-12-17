use std::{error::Error, io::Write};

use agentor_runtime::{
    PermissionMode, RuntimeError, SessionHandle, Workspace, WorkspaceTrust,
    interactive::InteractiveSessions,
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
    let trust = match policy.workspace_trust() {
        WorkspaceTrust::Trusted => "trusted",
        WorkspaceTrust::Undecided => "undecided",
        WorkspaceTrust::Untrusted => "untrusted",
    };
    let workers = match manager {
        _ if policy.workspace_trust() == WorkspaceTrust::Untrusted => "disabled by workspace trust",
        Some(m) if m.automatic_delegation() => {
            if !m.project_journal() {
                "research only (coding requires the project journal)"
            } else {
                match (policy.workspace_trust(), policy.mode()) {
                    (WorkspaceTrust::Trusted, PermissionMode::ReadOnly) => {
                        "research only (coding needs /mode read-write)"
                    }
                    (WorkspaceTrust::Trusted, _) => "research and coding",
                    (_, PermissionMode::ReadOnly) => {
                        "research only (coding needs /trust session and /mode read-write)"
                    }
                    _ => "research only (coding needs /trust session)",
                }
            }
        }
        _ => "disabled for this launch",
    };
    TerminalRenderer::new(output).render(TerminalEvent::Result(&format!(
        "Workspace: {trust} · Mode: {} · Automatic workers: {workers}",
        super::mode::name(policy.mode())
    )))?;
    Ok(())
}

pub(super) fn handle(
    argument: &str,
    session: &SessionHandle,
    workspace: &Workspace,
    manager: Option<&mut InteractiveSessions>,
    input: &mut impl PromptInput,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    match argument {
        "" | "status" => return show(session, manager.as_deref(), output),
        "session" => {}
        _ => return Err("Usage: /trust [status|session]".into()),
    }
    match session.permission_policy()?.workspace_trust() {
        WorkspaceTrust::Untrusted => return Err(RuntimeError::UntrustedWorkspace.into()),
        WorkspaceTrust::Trusted => return show(session, manager.as_deref(), output),
        WorkspaceTrust::Undecided => {}
    }
    let manager = manager.ok_or("Trust requires an interactive session")?;
    if !input.is_interactive() {
        return Err("Trust requires confirmation in an interactive terminal".into());
    }
    let prompt = format!(
        "Trust {:?} for session #{} until exit? Git filters, configured services and coding workers may execute project code. Mode stays {}. Type yes to trust.",
        workspace.root(),
        manager.current().number,
        super::mode::name(session.permission_policy()?.mode())
    );
    if !super::confirm(input, output, &prompt)? {
        TerminalRenderer::new(output).render(TerminalEvent::Result("Trust unchanged."))?;
        return Ok(());
    }
    manager.trust_session()?;
    show(session, Some(manager), output)?;
    TerminalRenderer::new(output).render(TerminalEvent::Result(
        "Session only. Send a new message to retry; no previous action was replayed.",
    ))?;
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

    #[test]
    fn trust_requires_operator_and_stays_with_live_conversation() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        std::fs::write(
            dir.path().join("config.toml"),
            "[defaults]\nmodel='fixture/default'\n[providers.fixture]\ntype='openai-compatible'\nbase_url='http://127.0.0.1:1/v1'\napi_key='fixture'\n[providers.fixture.models.default]\nid='local'",
        )?;
        let open = |trust| {
            InteractiveSessions::open(
                BootstrapOptions {
                    directory: dir.path(),
                    home: Some(dir.path()),
                    config_path: Some(Path::new("config.toml")),
                    profile: None,
                    policy: read_only_policy().with_workspace_trust(trust),
                },
                SessionServices::default(),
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
        assert!(String::from_utf8(out)?.contains("coding needs /mode read-write"));
        let fork = manager.create("fork", true)?;
        assert_eq!(fork.session.permission_policy()?, read_only_policy());
        assert_eq!(
            manager.switch(number)?.session.permission_policy()?,
            trusted
        );
        assert_eq!(
            manager.change_model(None)?.session.permission_policy()?,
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
