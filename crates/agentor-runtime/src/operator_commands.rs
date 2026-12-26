//! Execution shared by interactive clients. Clients only deliver the command and render the outcome.
use std::{error::Error, path::Path};

use agentor_protocol::{OperatorCommand, SessionPhase, TrustCommand, TrustScope};

use crate::{
    PermissionMode, PermissionPolicy, RuntimeError, SessionHandle, WorkspaceTrust,
    interactive::InteractiveSessions,
};

pub async fn execute(
    command: OperatorCommand,
    session: &SessionHandle,
    sessions: Option<&mut InteractiveSessions>,
) -> Result<String, Box<dyn std::error::Error>> {
    if matches!(session.phase(), SessionPhase::Running) {
        return Err("Wait for the current turn to finish before running a command.".into());
    }
    match command {
        OperatorCommand::Trust(TrustCommand::Status) => Ok(trust_status(
            session.permission_policy()?,
            sessions.as_deref(),
        )),
        OperatorCommand::Trust(TrustCommand::Grant(_)) => {
            Err("Granting trust requires explicit confirmation.".into())
        }
        OperatorCommand::RefreshModels => {
            let sessions = sessions.ok_or("Model refresh requires a configured session.")?;
            let (count, failed) = sessions.refresh_models().await;
            let note = if failed.is_empty() {
                String::new()
            } else {
                format!(" · Failed: {}", failed.join(", "))
            };
            Ok(format!("Available models: {count}{note}"))
        }
        OperatorCommand::Compact => Ok(if session.compact_recent().await? {
            "Session context compacted."
        } else {
            "No older turns to compact."
        }
        .into()),
        OperatorCommand::InstallSummary { turns, summary } => {
            session.install_summary(turns, summary)?;
            Ok(format!("Summary applied · {turns} turns"))
        }
    }
}

pub fn trust_status(policy: PermissionPolicy, sessions: Option<&InteractiveSessions>) -> String {
    let trust = match policy.workspace_trust() {
        WorkspaceTrust::Trusted if sessions.is_some_and(InteractiveSessions::workspace_trusted) => {
            "trusted (workspace)"
        }
        WorkspaceTrust::Trusted => "trusted (session)",
        WorkspaceTrust::Undecided => "undecided",
        WorkspaceTrust::Untrusted => "untrusted",
    };
    let mode = match policy.mode() {
        PermissionMode::ReadOnly => "read-only",
        PermissionMode::ReadWrite => "read-write",
        PermissionMode::Bypass => "bypass",
    };
    let workers = match sessions {
        _ if policy.workspace_trust() == WorkspaceTrust::Untrusted => "disabled by workspace trust",
        Some(sessions) if sessions.automatic_delegation() && !sessions.project_services() => {
            "research only (coding requires a project session, without --session)"
        }
        Some(sessions) if sessions.automatic_delegation() => {
            match (policy.workspace_trust(), policy.mode()) {
                (WorkspaceTrust::Trusted, PermissionMode::ReadOnly) => {
                    "research only (coding needs write access)"
                }
                (WorkspaceTrust::Trusted, _) => "research and coding",
                (_, PermissionMode::ReadOnly) => {
                    "research only (coding needs trust and write access)"
                }
                _ => "research only (coding needs trust)",
            }
        }
        _ => "disabled for this launch",
    };
    format!("Workspace: {trust} · Mode: {mode} · Automatic workers: {workers}")
}

/// Returns false when the requested scope is already trusted. A saved refusal
/// cannot be overridden by an interactive command.
pub fn needs_trust_grant(
    policy: PermissionPolicy,
    sessions: Option<&InteractiveSessions>,
    scope: TrustScope,
) -> Result<bool, RuntimeError> {
    match policy.workspace_trust() {
        WorkspaceTrust::Untrusted => Err(RuntimeError::UntrustedWorkspace),
        WorkspaceTrust::Trusted => Ok(scope == TrustScope::Workspace
            && !sessions.is_some_and(InteractiveSessions::workspace_trusted)),
        WorkspaceTrust::Undecided => Ok(true),
    }
}

/// Interactive clients must call this only after explicit operator confirmation
/// for the current workspace and session. The underlying grant rechecks that
/// the session is idle and the workspace is not explicitly untrusted.
pub fn grant_confirmed_trust(
    scope: TrustScope,
    session: &SessionHandle,
    sessions: &mut InteractiveSessions,
    database: Option<&Path>,
) -> Result<String, Box<dyn Error>> {
    if !needs_trust_grant(session.permission_policy()?, Some(sessions), scope)? {
        return Ok(trust_status(session.permission_policy()?, Some(sessions)));
    }
    let note = match scope {
        TrustScope::Session => {
            sessions.trust_session()?;
            "Session only. No previous action was replayed."
        }
        TrustScope::Workspace => {
            sessions
                .trust_workspace(database.ok_or("No workspace trust database is configured.")?)?;
            "Workspace trust saved. No previous action was replayed."
        }
    };
    let status = trust_status(session.permission_policy()?, Some(sessions));
    Ok(format!("{status} · {note}"))
}
