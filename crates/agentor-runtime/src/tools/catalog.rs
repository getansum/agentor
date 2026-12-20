use agentor_config::EditFormat;
use agentor_core::{PermissionAction, PermissionDecision, PermissionPolicy, Session, SessionError};
use agentor_model::ToolDefinition;
use agentor_tools::builtin::{Catalog, Tool, delegation, history, memory};
use serde_json::Value;

use crate::agents::AgentMailbox;

use super::{allows, builtin_available, commands, git, mcp, mcp_available, symbols};

#[derive(Clone, Copy, Default)]
pub(super) struct Extensions {
    pub(super) local_only: bool,
    pub(super) mailbox: bool,
    pub(super) coding_worker: bool,
    pub(super) memory: bool,
    pub(super) mcp: bool,
    pub(super) lsp: bool,
    pub(super) delegation: bool,
    pub(super) automatic_delegation: bool,
    pub(super) project_journal: bool,
    pub(super) embeddings: bool,
    pub(super) history: bool,
}

impl Extensions {
    pub(super) fn source_reports(self, policy: PermissionPolicy) -> bool {
        self.local_only
            && self.mailbox
            && !self.coding_worker
            && policy.mode() == agentor_core::PermissionMode::ReadOnly
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SetPermissionModeError {
    #[error("delegated sessions are restricted to read-only mode")]
    LocalOnly,
    #[error(transparent)]
    Catalog(#[from] serde_json::Error),
    #[error(transparent)]
    Session(#[from] SessionError),
}

/// Builds the standard read-only catalog used by CLI tests.
#[cfg(any(test, feature = "test-support"))]
pub fn definitions() -> serde_json::Result<Vec<ToolDefinition>> {
    definitions_for(super::read_only_policy(), EditFormat::Exact)
}

/// Build the model's catalog with the same policy passed to the runner.
#[cfg(any(test, feature = "test-support"))]
pub fn definitions_for(
    policy: PermissionPolicy,
    format: EditFormat,
) -> serde_json::Result<Vec<ToolDefinition>> {
    catalog_for(policy, format, false)
}

fn catalog_for(
    policy: PermissionPolicy,
    format: EditFormat,
    source_reports: bool,
) -> serde_json::Result<Vec<ToolDefinition>> {
    let mut definitions = Vec::new();
    if allows(policy, PermissionAction::ReadProject) {
        let can_edit = allows(policy, PermissionAction::WriteProject);
        definitions.extend(Catalog::inspection(can_edit, format));
        if let Some(read) = definitions.iter_mut().find(|tool| tool["name"] == "read")
            && let Value::String(description) = &mut read["description"]
        {
            description
                .push_str(" For PNG, JPEG, GIF or WebP pass path alone; use view_image for crops.");
        }
        definitions.push(serde_json::json!({
            "name":"view_image",
            "description":"Inspect a project PNG, JPEG, GIF or WebP. Optional crop [x,y,width,height] in original pixels, then downscale preserving aspect ratio.",
            "parameters":{"type":"object","properties":{
                "path":{"type":"string"},
                "crop":{"type":"array","items":{"type":"integer","minimum":0},"minItems":4,"maxItems":4},
                "max_edge":{"type":"integer","minimum":1}
            },"required":["path"],"additionalProperties":false}
        }));
        definitions.extend(symbols::definitions());
        definitions.extend(Catalog::read_extras(can_edit));
    }
    definitions.push(Catalog::question());
    if allows(policy, PermissionAction::WriteProject) {
        definitions.extend(Catalog::write(format));
    }
    if !matches!(
        policy.evaluate(PermissionAction::DeleteProject),
        PermissionDecision::Deny(_)
    ) {
        definitions.push(Catalog::delete());
    }
    if commands::available(policy) {
        definitions.extend(agentor_tools::builtin::commands::definitions());
    }
    if allows(policy, PermissionAction::ActivateExecutableSettings) {
        definitions.extend(git::definitions());
    }
    let mut definitions: Vec<_> = serde_json::from_value(Value::Array(definitions))?;
    definitions.push(crate::goal::tool::definition(source_reports));
    if allows(policy, PermissionAction::ReadProject) {
        definitions.push(crate::process::output_tool(false)?);
        definitions.push(crate::process::output_tool(true)?);
    }
    Ok(definitions)
}

pub(super) fn session_definitions(
    policy: PermissionPolicy,
    format: EditFormat,
    extensions: Extensions,
) -> serde_json::Result<Vec<ToolDefinition>> {
    let mut definitions = catalog_for(policy, format, extensions.source_reports(policy))?;
    definitions.retain(|definition| {
        Tool::from_name(&definition.name)
            .is_none_or(|tool| builtin_available(tool, extensions.local_only))
    });
    if super::session_actions::available(policy, extensions.local_only) {
        definitions.push(super::session_actions::definition()?);
    }
    if extensions.mailbox {
        definitions.extend(AgentMailbox::tool_definitions());
    }
    if extensions.memory {
        definitions.extend(memory::definitions()?);
    }
    if extensions.mcp && !extensions.local_only && mcp_available(policy) {
        definitions.extend(mcp::definitions()?);
    }
    if extensions.lsp && allows(policy, PermissionAction::ActivateExecutableSettings) {
        definitions.extend(Catalog::language_server()?);
        if allows(policy, PermissionAction::WriteProject) {
            definitions.push(Catalog::apply_rename()?);
        }
    }
    if extensions.delegation {
        let mut tools = delegation::definitions()?;
        // Review/publish/accept require the same workspace access as their handlers.
        // The current result can select schemas, but cannot add to this catalog.
        if policy.workspace_trust() != agentor_core::WorkspaceTrust::Trusted
            || policy.mode() == agentor_core::PermissionMode::ReadOnly
        {
            tools.retain(|tool| {
                !matches!(
                    tool.name.as_str(),
                    "agent_diff" | "agent_publish" | "agent_accept" | "agent_cleanup"
                )
            });
        }
        for tool in &mut tools {
            if tool.name == "agent_start" {
                if extensions.automatic_delegation
                    && let Some(properties) = tool.parameters["properties"].as_object_mut()
                {
                    properties.remove("profile");
                }
                let reason = if !extensions.automatic_delegation {
                    Some("automatic delegation is disabled")
                } else if !extensions.project_journal {
                    Some("implementation requires the default project journal")
                } else if policy.workspace_trust() != agentor_core::WorkspaceTrust::Trusted {
                    Some(
                        "the operator must authorize workspace trust via /trust session and enable write access",
                    )
                } else if policy.mode() == agentor_core::PermissionMode::ReadOnly {
                    Some("the operator must enable /mode read-write")
                } else {
                    None
                };
                if let Some(reason) = reason {
                    tool.description = Some(format!(
                        "Research only: {reason}. Omit item; paths are optional research hints, not access restrictions. Do not create implementation items until coding is available."
                    ));
                }
                if extensions.automatic_delegation
                    && let Some(description) = &mut tool.description
                {
                    description.push_str(" Workers inherit the foreground profile and model.");
                }
            }
        }
        definitions.extend(tools);
    } else if extensions.mailbox && !extensions.local_only {
        definitions.extend(
            delegation::definitions()?
                .into_iter()
                .filter(|tool| tool.name == "agent_status"),
        );
    }
    if extensions.embeddings {
        definitions.push(Catalog::semantic_search()?);
    }
    if extensions.history {
        definitions.extend(history::definitions(allows(
            policy,
            PermissionAction::WriteProject,
        ))?);
    }
    Ok(definitions)
}

pub(crate) fn configure_catalog(
    session: &mut Session,
    policy: PermissionPolicy,
    format: EditFormat,
) -> Result<(), SetPermissionModeError> {
    install_catalog(session, policy, format, Extensions::default())
}

pub(super) fn install_catalog(
    session: &mut Session,
    policy: PermissionPolicy,
    format: EditFormat,
    extensions: Extensions,
) -> Result<(), SetPermissionModeError> {
    let definitions = session_definitions(policy, format, extensions)?;
    // Keep direct execution visible if the session cannot discover it or lacks a shell.
    let defer_exec = definitions.iter().any(|tool| tool.name == "tool_search")
        && definitions.iter().any(|tool| tool.name == "shell");
    let (mut core, deferred): (Vec<_>, Vec<_>) = definitions.into_iter().partition(|tool| {
        if let Some(builtin) = Tool::from_name(&tool.name) {
            return builtin.is_eager() || matches!(builtin, Tool::SkillRead | Tool::SkillsList);
        }
        if tool.name == "exec" {
            return !defer_exec;
        }
        matches!(
            tool.name.as_str(),
            "symbols" | "shell" | "git_status" | crate::goal::tool::NAME
        ) || extensions.mailbox
            && matches!(
                tool.name.as_str(),
                "team_send" | "team_receive" | "team_board" | "agent_status"
            )
            || extensions.local_only && matches!(tool.name.as_str(), "team_claim" | "team_submit")
            || extensions.automatic_delegation
                && matches!(
                    tool.name.as_str(),
                    "agent_start" | "agent_status" | "agent_wait"
                )
    });
    crate::instructions::guide_tool_discovery(&mut core, &deferred);
    agentor_diagnostics::info!(event="tool_catalog", mode=?policy.mode(), trust=?policy.workspace_trust(), worker=extensions.local_only, automatic=extensions.automatic_delegation, project_journal=extensions.project_journal,
        eager=?core.iter().map(|tool| &tool.name).collect::<Vec<_>>(),
        deferred=?deferred.iter().map(|tool| &tool.name).collect::<Vec<_>>());
    session.replace_tool_catalog(core, deferred)?;
    Ok(())
}
