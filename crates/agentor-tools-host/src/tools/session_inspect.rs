//! `session_inspect`: the model reads the conditions of its own session — the
//! client, its role, the model that answers and why, access mode and trust.
//! The answer is the dispatcher's projection; nothing is read from the
//! network, the configuration files or the conversation.

use std::error::Error;

use agentor_model::ToolDefinition;
use agentor_protocol::{SessionOrigin, SessionProjection};
use serde::Deserialize;
use serde_json::{Value, json};

pub(super) const NAME: &str = "session_inspect";

/// Only the primary agent of a conversation an operator drives may inspect it,
/// unless the launch configuration turns environment control off. Workers and
/// headless runs have no schema and a direct call is rejected.
pub(super) fn available(local_only: bool, origin: &SessionOrigin) -> bool {
    !local_only && origin.client.is_interactive() && origin.control.informs()
}

pub(super) fn definition() -> serde_json::Result<ToolDefinition> {
    serde_json::from_value(json!({
        "name": NAME,
        "description": "Read this session's conditions: client kind, role, active profile, the model answering this request with the reason it was selected, access mode and workspace trust. Takes no arguments and changes nothing. Access mode does not guarantee that a specific operation is allowed.",
        "parameters": {"type":"object", "additionalProperties":false, "required":[], "properties":{}}
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {}

pub(super) fn read(projection: &SessionProjection, args: Value) -> Result<Value, Box<dyn Error>> {
    let Request {} = serde_json::from_value(args)?;
    Ok(serde_json::to_value(projection)?)
}

#[cfg(test)]
mod tests {
    use agentor_core::{DeletionPolicy, PermissionMode, PermissionPolicy, Session, WorkspaceTrust};
    use agentor_model::ToolCall;
    use agentor_protocol::{ClientKind, ControlMode, ModelSelection, ModelSource};
    use agentor_tools::Workspace;

    use super::*;
    use crate::tools::{Dispatcher, ToolOutput};

    fn origin(client: ClientKind) -> SessionOrigin {
        SessionOrigin {
            client,
            profile: Some("developer".into()),
            model: ModelSelection {
                key: Some("local/X".into()),
                source: ModelSource::Profile,
            },
            ..Default::default()
        }
    }

    fn dispatcher(workspace: &Workspace, client: ClientKind) -> Dispatcher {
        let policy = PermissionPolicy::new(
            PermissionMode::ReadOnly,
            DeletionPolicy::Deny,
            WorkspaceTrust::Undecided,
        );
        Dispatcher::new(workspace, policy).with_origin(origin(client))
    }

    async fn invoke(
        dispatcher: &mut Dispatcher,
        name: &str,
        arguments: Value,
    ) -> Result<Value, Box<dyn Error>> {
        let call = ToolCall {
            id: "call".into(),
            name: name.into(),
            arguments: serde_json::from_value(arguments).unwrap(),
        };
        match dispatcher.invoke(&call).await? {
            ToolOutput::Data(value) => Ok(value),
            ToolOutput::Question(_) => panic!("expected data"),
        }
    }

    fn advertises(dispatcher: &Dispatcher) -> bool {
        dispatcher
            .catalog()
            .unwrap()
            .iter()
            .any(|tool| tool.name == NAME)
    }

    #[tokio::test]
    async fn the_primary_agent_finds_the_schema_and_reads_only_allowed_fields() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let mut dispatcher = dispatcher(&workspace, ClientKind::Desktop);
        assert!(advertises(&dispatcher));

        let found = invoke(&mut dispatcher, "tool_search", json!({"names":[NAME]}))
            .await
            .unwrap();
        assert_eq!(found["unavailable"], json!([]));
        assert_eq!(dispatcher.take_selected_tools().unwrap(), [NAME]);

        let data = invoke(&mut dispatcher, NAME, json!({})).await.unwrap();
        assert_eq!(
            data,
            json!({
                "version": 1,
                "client": "desktop",
                "scope": "project",
                "role": "primary",
                "profile": "developer",
                "model": {"key": "local/X", "source": "profile"},
                "workspace_trusted": false,
                "access_mode": "read_only",
                "next_model": null
            })
        );
        // No path, title or identifier of the workspace leaks into the answer.
        let text = data.to_string();
        assert!(!text.contains(&directory.path().display().to_string()));
    }

    #[tokio::test]
    async fn a_manual_change_is_visible_to_the_next_call() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let mut dispatcher = dispatcher(&workspace, ClientKind::Cli);
        let mut session = Session::new("model".into(), String::new(), vec![]);
        dispatcher.install_catalog(&mut session).unwrap();

        dispatcher
            .set_permission_mode(&mut session, PermissionMode::ReadWrite)
            .unwrap();
        dispatcher.set_origin(SessionOrigin {
            model: ModelSelection {
                key: Some("local/Y".into()),
                source: ModelSource::Explicit,
            },
            ..origin(ClientKind::Cli)
        });

        let data = invoke(&mut dispatcher, NAME, json!({})).await.unwrap();
        assert_eq!(data["access_mode"], "read_write");
        assert_eq!(data["model"], json!({"key":"local/Y","source":"explicit"}));
        assert_eq!(data["client"], "cli");
    }

    #[tokio::test]
    async fn extra_arguments_are_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let mut dispatcher = dispatcher(&workspace, ClientKind::Cli);
        for arguments in [
            json!({"session":"other"}),
            json!({"trusted":true}),
            json!({"path":"/etc"}),
        ] {
            assert!(invoke(&mut dispatcher, NAME, arguments).await.is_err());
        }
    }

    #[tokio::test]
    async fn a_launch_with_control_off_has_no_schema_and_no_direct_call() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let mut off = dispatcher(&workspace, ClientKind::Cli).with_origin(SessionOrigin {
            control: ControlMode::Off,
            ..origin(ClientKind::Cli)
        });
        assert!(!advertises(&off));
        assert!(invoke(&mut off, NAME, json!({})).await.is_err());
    }

    #[tokio::test]
    async fn workers_headless_and_unidentified_clients_have_no_schema_and_no_direct_call() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let worker = dispatcher(&workspace, ClientKind::Desktop).local_only();
        let headless = dispatcher(&workspace, ClientKind::Headless);
        let unidentified = dispatcher(&workspace, ClientKind::Unknown);
        for mut hidden in [worker, headless, unidentified] {
            assert!(!advertises(&hidden));
            assert!(invoke(&mut hidden, NAME, json!({})).await.is_err());
            let missed = invoke(&mut hidden, "tool_search", json!({"names":[NAME]}))
                .await
                .unwrap();
            assert_eq!(missed["unavailable"], json!([NAME]));
            assert_eq!(missed["unavailable_details"][0]["code"], "role_restricted");
            assert!(
                hidden
                    .take_selected_tools()
                    .is_none_or(|tools| tools.is_empty())
            );
        }
    }

    #[test]
    fn a_worker_reports_its_role_in_the_projection() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let worker = dispatcher(&workspace, ClientKind::Cli).local_only();
        assert_eq!(
            worker.session_projection().role,
            agentor_protocol::SessionRole::Worker
        );
    }
}
