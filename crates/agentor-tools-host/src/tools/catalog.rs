use agentor_config::EditFormat;
use agentor_core::{PermissionAction, PermissionDecision, PermissionPolicy, Session, SessionError};
use agentor_model::ToolDefinition;
use agentor_tools::builtin::{Catalog, Tool, delegation, history, memory};
use serde_json::Value;

use super::mailbox::AgentMailbox;

use super::{allows, builtin_available, commands, git, mcp, mcp_available, symbols};

#[derive(Default)]
pub(super) struct Extensions {
    pub(super) local_only: bool,
    pub(super) mailbox: bool,
    pub(super) coding_worker: bool,
    pub(super) memory: bool,
    pub(super) mcp: bool,
    pub(super) lsp: bool,
    pub(super) delegation: bool,
    pub(super) automatic_delegation: bool,
    pub(super) worker_profiles: Vec<String>,
    pub(super) project_services: bool,
    pub(super) embeddings: bool,
    pub(super) history: bool,
    pub(super) yield_enabled: bool,
    /// Whether the session may read its own conditions with `session_inspect`.
    pub(super) inspect: bool,
    /// Whether the session may propose a model for one message.
    pub(super) model_choice: bool,
    /// Whether the session may propose a change of a project setting.
    pub(super) settings: bool,
}

pub(super) fn research_submission(name: &str) -> bool {
    matches!(name, "team_claim" | "team_finish" | "team_submit")
}

pub(super) const IMPLEMENTATION_HINT: &str = "Finish with a final reply. Implementation work is automatically submitted for coordinator review, publication and acceptance.";

impl Extensions {
    /// Explain only exact misses; never expose or select a filtered schema.
    pub(super) fn explain_unavailable(&self, policy: PermissionPolicy, data: &mut Value) {
        let Some(names) = data["unavailable"]
            .as_array()
            .filter(|names| !names.is_empty())
        else {
            return;
        };
        let details = names.iter().filter_map(Value::as_str).map(|name| {
            let (code, reason, next_action) = self.unavailable_reason(policy, name);
            serde_json::json!({"name":name,"code":code,"reason":reason,"next_action":next_action})
        }).collect();
        data["unavailable_details"] = Value::Array(details);
    }

    fn unavailable_reason(
        &self,
        policy: PermissionPolicy,
        name: &str,
    ) -> (&'static str, &'static str, &'static str) {
        use agentor_tools::builtin::commands::Process;
        let process = Process::handles(name);
        let command = process || matches!(name, "shell" | "exec");
        let builtin = Tool::from_name(name);
        let agent = delegation::handles(name);
        let team = matches!(
            name,
            "team_send" | "team_receive" | "team_board" | "team_claim" | "team_submit"
        );
        let integration = matches!(
            name,
            "agent_diff" | "agent_publish" | "agent_accept" | "agent_cleanup"
        );
        let lsp = matches!(
            name,
            "definitions" | "references" | "diagnostics" | "rename_symbol" | "apply_rename_symbol"
        );
        let write = builtin.is_some_and(|tool| {
            matches!(
                tool.access(),
                agentor_tools::builtin::Access::Write | agentor_tools::builtin::Access::Delete
            )
        }) || matches!(name, "file_undo" | "file_redo" | "apply_rename_symbol");
        if self.coding_worker && research_submission(name) {
            return (
                "role_restricted",
                "Research or manual work only.",
                IMPLEMENTATION_HINT,
            );
        }
        if process && self.coding_worker {
            return (
                "role_restricted",
                "Implementation workers run only foreground checks.",
                "Run shell or exec without background or pty.",
            );
        }
        if self.local_only
            && (agent
                || mcp::handles(name)
                || matches!(name, "session_actions" | "session_yield")
                || builtin.is_some_and(|tool| !builtin_available(tool, true))
                || (!self.coding_worker && (command || write)))
        {
            return (
                "role_restricted",
                "Unavailable to this local-only worker.",
                "Ask the coordinator for help.",
            );
        }
        if policy.mode() == agentor_core::PermissionMode::ReadOnly
            && (command || write || mcp::handles(name) || (integration && self.delegation))
        {
            return (
                "read_only",
                "Requires a writable session.",
                "Use read tools or ask the operator for write access.",
            );
        }
        if !allows(policy, PermissionAction::ActivateExecutableSettings)
            && (git::handles(name)
                || lsp
                || mcp::handles(name)
                || name == "session_actions"
                || (integration && self.delegation))
        {
            return (
                "workspace_trust_required",
                "Requires a trusted workspace.",
                "Ask the operator to review workspace trust.",
            );
        }
        if name == "delete" {
            return (
                "permission_denied",
                "Deletion disabled by policy.",
                "Ask the operator to review deletion policy.",
            );
        }
        if agent
            || team
            || lsp
            || mcp::handles(name)
            || memory::Request::handles(name)
            || history::Request::handles(name)
            || matches!(name, "semantic_search" | "session_yield")
            || builtin.is_some()
        {
            return (
                "not_enabled",
                "Not enabled in this session.",
                "Use tool_list to find available alternatives.",
            );
        }
        if name == super::session_inspect::NAME {
            return (
                "role_restricted",
                "Only the primary agent of an interactive session can inspect it.",
                "Rely on the Session environment status of this request.",
            );
        }
        if super::session_models::handles(name) {
            return (
                "not_enabled",
                "One-time model choice is not enabled in this session.",
                "Tell the operator they can select a model in the client.",
            );
        }
        if super::session_settings::handles(name) {
            return (
                "not_enabled",
                "Project settings cannot be proposed in this session.",
                "Tell the operator they can set the model of new conversations in the client.",
            );
        }
        (
            "unknown_tool",
            "Unknown tool name.",
            "Check exact names with tool_list.",
        )
    }

    pub(super) fn source_reports(&self, policy: PermissionPolicy) -> bool {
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
pub fn definitions() -> serde_json::Result<Vec<ToolDefinition>> {
    session_definitions(
        super::read_only_policy(),
        EditFormat::Exact,
        &Extensions::default(),
        None,
    )
}

/// Build the model's catalog with the same policy passed to the runner.
pub fn definitions_for(
    policy: PermissionPolicy,
    format: EditFormat,
) -> serde_json::Result<Vec<ToolDefinition>> {
    session_definitions(policy, format, &Extensions::default(), None)
}

/// The catalog of a session bound to a runtime host: what [`definitions_for`]
/// builds plus the host's own `session_goal` tool. No workspace is needed;
/// the extensions of a session that has not attached any service are the
/// defaults.
pub fn hosted_definitions(
    policy: PermissionPolicy,
    format: EditFormat,
    goal_tool: &dyn crate::host::HostGoalTool,
) -> serde_json::Result<Vec<ToolDefinition>> {
    session_definitions(policy, format, &Extensions::default(), Some(goal_tool))
}

fn catalog_for(
    policy: PermissionPolicy,
    format: EditFormat,
    extensions: &Extensions,
    goal_tool: Option<&dyn crate::host::HostGoalTool>,
) -> serde_json::Result<Vec<ToolDefinition>> {
    let mut definitions = Vec::new();
    if allows(policy, PermissionAction::ReadProject) {
        let can_edit = allows(policy, PermissionAction::WriteProject);
        definitions.extend(Catalog::inspection(format));
        if let Some(read) = definitions.iter_mut().find(|tool| tool["name"] == "read")
            && let Value::String(description) = &mut read["description"]
        {
            description
                .push_str(" To see a PNG, JPEG, GIF or WebP image, pass its path alone; do not decode it with a script. Use view_image for crops.");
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
        if extensions.coding_worker {
            definitions.extend(agentor_tools::builtin::commands::foreground_definitions());
        } else {
            definitions.extend(agentor_tools::builtin::commands::definitions());
        }
    }
    if allows(policy, PermissionAction::ActivateExecutableSettings) {
        definitions.extend(git::definitions());
    }
    let mut definitions: Vec<_> = serde_json::from_value(Value::Array(definitions))?;
    if let Some(goal) = goal_tool {
        definitions.push(goal.definition(extensions.source_reports(policy)));
    }
    if allows(policy, PermissionAction::ReadProject) {
        definitions.push(agentor_executor::command::output_tool(false)?);
        definitions.push(agentor_executor::command::output_tool(true)?);
    }
    Ok(definitions)
}

pub(super) fn session_definitions(
    policy: PermissionPolicy,
    format: EditFormat,
    extensions: &Extensions,
    goal_tool: Option<&dyn crate::host::HostGoalTool>,
) -> serde_json::Result<Vec<ToolDefinition>> {
    let mut definitions = catalog_for(policy, format, extensions, goal_tool)?;
    definitions.retain(|definition| {
        Tool::from_name(&definition.name)
            .is_none_or(|tool| builtin_available(tool, extensions.local_only))
    });
    if super::session_actions::available(policy, extensions.local_only) {
        definitions.push(super::session_actions::definition()?);
    }
    if extensions.inspect {
        definitions.push(super::session_inspect::definition()?);
    }
    if extensions.model_choice {
        definitions.extend(super::session_models::definitions()?);
    }
    if extensions.settings {
        definitions.extend(super::session_settings::definitions()?);
    }
    if extensions.yield_enabled && !extensions.local_only {
        definitions.push(serde_json::from_value(serde_json::json!({
            "name":"session_yield",
            "description":"Call alone with reason and exactly one trigger: process_id, agent_id (current delegated turn), or seconds (one-shot delay). Armed ends this turn and resumes automatically on completion, failure or timeout, not cancellation. Ready means continue now. Collect worker results with agent_status. For in-turn waits use process_wait or agent_wait.",
            "parameters":{"type":"object","properties":{
                "process_id":{"type":"integer","minimum":0},
                "monitor":{"type":"string","minLength":1,"maxLength":512,"description":"Only with process_id. Wake once on this case-sensitive literal (max 512 UTF-8 bytes) in stdout or stderr, including recent tails, or on exit if not matched."},
                "agent_id":{"type":"string","minLength":1},
                "seconds":{"type":"integer","minimum":1,"maximum":86400},
                "reason":{"type":"string","minLength":1,"description":"What to check after completion."}
            },"required":["reason"],"additionalProperties":false}
        }))?);
    }
    if extensions.mailbox {
        definitions.extend(
            AgentMailbox::tool_definitions()
                .into_iter()
                .filter(|tool| !(extensions.coding_worker && research_submission(&tool.name))),
        );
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
                    if extensions.worker_profiles.is_empty() {
                        properties.remove("profile");
                    } else {
                        properties["profile"] = serde_json::json!({
                            "type": "string",
                            "enum": extensions.worker_profiles,
                            "description": "Select a configured role whose name matches the assignment. Omit to inherit the active model and profile."
                        });
                    }
                }
                let reason = if !extensions.automatic_delegation {
                    Some("delegation is disabled for this launch")
                } else if !extensions.project_services {
                    Some("implementation needs a project session (launch without --session)")
                } else if policy.workspace_trust() != agentor_core::WorkspaceTrust::Trusted {
                    Some("implementation needs workspace trust (/trust session) and write access")
                } else if policy.mode() == agentor_core::PermissionMode::ReadOnly {
                    Some("implementation needs write access (/mode read-write)")
                } else {
                    None
                };
                // Keep the full description: research workers stay available, and the
                // model should still see when delegation applies. State the current
                // limit and the operator action instead of a blanket prohibition.
                if let Some(reason) = reason {
                    tool.description = Some(format!(
                        "{} Current session: research workers only, because {reason}. Omit item and do not create implementation items until it is enabled.",
                        tool.description.as_deref().unwrap_or_default()
                    ));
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

/// Installs the standard catalog on a session that has no dispatcher, for
/// example a workflow run or a read-only inspection.
pub fn configure_catalog(
    session: &mut Session,
    policy: PermissionPolicy,
    format: EditFormat,
) -> Result<(), SetPermissionModeError> {
    install_catalog(session, policy, format, Extensions::default(), None)
}

pub(super) fn install_catalog(
    session: &mut Session,
    policy: PermissionPolicy,
    format: EditFormat,
    extensions: Extensions,
    goal_tool: Option<&dyn crate::host::HostGoalTool>,
) -> Result<(), SetPermissionModeError> {
    let definitions = session_definitions(policy, format, &extensions, goal_tool)?;
    let has_shell = definitions.iter().any(|tool| tool.name == "shell");
    // Keep direct execution visible if the session cannot discover it or lacks a shell.
    let defer_exec = definitions.iter().any(|tool| tool.name == "tool_search") && has_shell;
    let (mut core, deferred): (Vec<_>, Vec<_>) = definitions.into_iter().partition(|tool| {
        if let Some(builtin) = Tool::from_name(&tool.name) {
            return builtin.is_eager() || matches!(builtin, Tool::SkillRead | Tool::SkillsList);
        }
        if tool.name == "exec" {
            return !defer_exec;
        }
        // Every finished command would load it, and a new schema makes the provider
        // read the whole conversation again.
        if tool.name == agentor_executor::command::PROCESS_LOG {
            return has_shell;
        }
        matches!(
            tool.name.as_str(),
            "symbols" | "shell" | "git_status" | "session_yield" | "session_goal"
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
    guide_tool_discovery(&mut core, &deferred);
    agentor_diagnostics::info!(event="tool_catalog", mode=?policy.mode(), trust=?policy.workspace_trust(), worker=extensions.local_only, automatic=extensions.automatic_delegation, project_services=extensions.project_services,
        eager=?core.iter().map(|tool| &tool.name).collect::<Vec<_>>(),
        deferred=?deferred.iter().map(|tool| &tool.name).collect::<Vec<_>>());
    session.replace_tool_catalog(core, deferred)?;
    Ok(())
}

#[test]
fn implementer_submission_misses_point_to_the_final_reply() {
    use agentor_core::{DeletionPolicy, PermissionMode, WorkspaceTrust};

    let worker = Extensions {
        local_only: true,
        coding_worker: true,
        mailbox: true,
        ..Extensions::default()
    };
    let policy = PermissionPolicy::new(
        PermissionMode::ReadWrite,
        DeletionPolicy::Deny,
        WorkspaceTrust::Trusted,
    );
    let names = ["team_claim", "team_submit", "team_finish"];
    let mut data = serde_json::json!({"unavailable": names});
    worker.explain_unavailable(policy, &mut data);

    for (index, name) in names.iter().enumerate() {
        let detail = &data["unavailable_details"][index];
        assert_eq!(detail["name"], *name);
        assert_eq!(detail["code"], "role_restricted");
        assert_eq!(detail["next_action"], IMPLEMENTATION_HINT);
    }
}

/// Extend `tool_search` with the discovery hints for the deferred tools the
/// session actually has. Only the catalog knows which tools are deferred, so
/// the guidance lives here rather than in the prompt.
pub(crate) fn guide_tool_discovery(core: &mut [ToolDefinition], deferred: &[ToolDefinition]) {
    let Some(description) = core
        .iter_mut()
        .find(|tool| tool.name == "tool_search")
        .and_then(|tool| tool.description.as_mut())
    else {
        return;
    };
    for (name, guidance) in [
        ("exec", "For shell-free argv, load exec."),
        (
            "mcp_call",
            "For external tools, discover mcp_servers, then query 'server-id tool keywords' to load matching schemas and mcp_call. Use mcp_result to page through retained outputs.",
        ),
        (
            "github_search_repos",
            "For public GitHub repositories, load github_search_repos.",
        ),
        (
            "web_download",
            "To save a file from a URL, load web_download.",
        ),
        ("move", "To move or rename a file, load move."),
        (
            "mkdir",
            "For an empty directory, load mkdir; write creates parents itself.",
        ),
        ("delete", "To delete a file, load delete."),
        (
            "semantic_search",
            "For related code when keywords are unknown, load semantic_search.",
        ),
        (
            "definitions",
            "For language-server navigation, load definitions.",
        ),
        (
            "session_inspect",
            "For the model answering now and why it was selected, access mode and workspace trust, load session_inspect.",
        ),
        (
            "session_propose_model",
            "To suggest another model of this connection for one message, load session_models and session_propose_model; only the operator decides.",
        ),
        (
            "setting_propose",
            "To keep a model for new conversations of this project, load setting_read and setting_propose; only the operator saves it.",
        ),
        (
            "apply_patch",
            "For a coordinated patch across files, load apply_patch.",
        ),
        (
            "agent_start",
            "For independent research or parallel implementation, load agent_start. Use read-only workers by default for research; for implementation in a trusted writable workspace, create a board item and select its paths. Outside Git, workers receive only copies of the selected files; check integration in the coordinator workspace. Review the result, publish it, check integration and accept it; return unpublished work for revision when needed.",
        ),
    ] {
        if deferred.iter().any(|tool| tool.name == name) {
            description.push(' ');
            description.push_str(guidance);
        }
    }
}
