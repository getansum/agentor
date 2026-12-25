//! The model's side of a one-time model choice: list the models of the
//! current connection, propose one of them for a single message, and read the
//! state of its own proposal. The operator decides through the client; no
//! schema here accepts a decision, a duration, a provider or another session.

use std::error::Error;

use agentor_model::ToolDefinition;
use agentor_protocol::{ModelSource, ProposalError, ProposalId, SessionOrigin, SessionProjection};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::next_model::{Conditions, NextModel, Proposed, options};

pub(super) const LIST: &str = "session_models";
pub(super) const PROPOSE: &str = "session_propose_model";
pub(super) const STATUS: &str = "session_proposal_status";

pub(super) fn handles(name: &str) -> bool {
    matches!(name, LIST | PROPOSE | STATUS)
}

/// Only the primary agent of a conversation an operator drives, and only when
/// the launch configuration enables the choice. Workers and headless runs
/// have no schema and a direct call is rejected.
pub(super) fn available(local_only: bool, origin: &SessionOrigin) -> bool {
    !local_only && origin.client.is_interactive() && origin.control.proposes()
}

pub(super) fn definitions() -> serde_json::Result<Vec<ToolDefinition>> {
    serde_json::from_value(json!([
        {
            "name": LIST,
            "description": "List the models of the current connection that may answer one message instead of the current model. Takes no arguments, reads only local configuration and changes nothing.",
            "parameters": {"type":"object", "additionalProperties":false, "required":[], "properties":{}}
        },
        {
            "name": PROPOSE,
            "description": "Propose a model from session_models for the operator's next message only. Returns at once with a proposal the operator must accept in the client; nothing changes until then, and your own text or a file is never a decision. Do not wait for the decision inside this turn.",
            "parameters": {"type":"object", "additionalProperties":false, "required":["model_key"], "properties":{
                "model_key":{"type":"string", "minLength":1, "description":"A key from session_models."}
            }}
        },
        {
            "name": STATUS,
            "description": "Read the state of your own model proposal and the reason it closed.",
            "parameters": {"type":"object", "additionalProperties":false, "required":["proposal_id"], "properties":{
                "proposal_id":{"type":"string", "minLength":1}
            }}
        }
    ]))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Propose {
    model_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Status {
    proposal_id: ProposalId,
}

/// Serves one of the three schemas for the tool call `call`. `projection`
/// states the conditions of the request that produced the call.
pub(super) fn invoke(
    name: &str,
    call: &str,
    args: Value,
    projection: &SessionProjection,
    origin: &SessionOrigin,
    proposals: &NextModel,
) -> Result<Value, Box<dyn Error>> {
    match name {
        LIST => {
            let List {} = serde_json::from_value(args)?;
            Ok(json!({
                "models": options(&origin.connection_models, projection.model.key.as_deref()),
                "next_model": projection.next_model,
            }))
        }
        PROPOSE => {
            let Propose { model_key } = serde_json::from_value(args)?;
            // This turn runs on a one-time choice; the next one returns to the
            // conversation's model, so nothing here describes its conditions.
            if origin.model.source == ModelSource::Once {
                return Err(ProposalError::Busy.into());
            }
            let proposed = proposals.propose(
                call,
                Conditions::of(projection),
                &origin.connection_models,
                &model_key,
            )?;
            Ok(match proposed {
                Proposed::NoChange => json!({"status": "no_change"}),
                Proposed::Receipt(proposal) => serde_json::to_value(proposal)?,
            })
        }
        STATUS => {
            let Status { proposal_id } = serde_json::from_value(args)?;
            Ok(serde_json::to_value(proposals.status(&proposal_id)?)?)
        }
        _ => Err(format!("unknown tool: {name}").into()),
    }
}

#[cfg(test)]
mod tests {
    use agentor_core::{DeletionPolicy, PermissionMode, PermissionPolicy, WorkspaceTrust};
    use agentor_model::ToolCall;
    use agentor_protocol::{
        ClientKind, ControlMode, ModelSelection, ProposalDecision, ProposalStatus,
    };
    use agentor_tools::Workspace;

    use super::*;
    use crate::tools::{Dispatcher, ToolOutput};

    fn origin(client: ClientKind, control: ControlMode) -> SessionOrigin {
        SessionOrigin {
            client,
            profile: None,
            model: ModelSelection {
                key: Some("local/X".into()),
                source: ModelSource::Default,
            },
            control,
            connection_models: vec!["local/X".into(), "local/Y".into()],
        }
    }

    fn dispatcher(workspace: &Workspace, origin: SessionOrigin) -> Dispatcher {
        let policy = PermissionPolicy::new(
            PermissionMode::ReadOnly,
            DeletionPolicy::Deny,
            WorkspaceTrust::Undecided,
        );
        Dispatcher::new(workspace, policy).with_origin(origin)
    }

    async fn invoke(
        dispatcher: &mut Dispatcher,
        id: &str,
        name: &str,
        arguments: Value,
    ) -> Result<Value, Box<dyn Error>> {
        let call = ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: serde_json::from_value(arguments).unwrap(),
        };
        match dispatcher.invoke(&call).await? {
            ToolOutput::Data(value) => Ok(value),
            ToolOutput::Question(_) => panic!("expected data"),
        }
    }

    fn advertised(dispatcher: &Dispatcher) -> Vec<String> {
        dispatcher
            .catalog()
            .unwrap()
            .into_iter()
            .map(|tool| tool.name)
            .filter(|name| handles(name))
            .collect()
    }

    #[tokio::test]
    async fn the_model_proposes_and_the_operator_decides() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let mut dispatcher = dispatcher(&workspace, origin(ClientKind::Cli, ControlMode::Once));
        assert_eq!(advertised(&dispatcher), [LIST, PROPOSE, STATUS]);
        let found = invoke(
            &mut dispatcher,
            "search",
            "tool_search",
            json!({"names":[LIST, PROPOSE, STATUS]}),
        )
        .await
        .unwrap();
        assert_eq!(found["unavailable"], json!([]));

        let listed = invoke(&mut dispatcher, "list", LIST, json!({}))
            .await
            .unwrap();
        assert_eq!(
            listed,
            json!({
                "models": [
                    {"key":"local/X", "label":"X", "current":true},
                    {"key":"local/Y", "label":"Y", "current":false}
                ],
                "next_model": null
            })
        );

        let same = invoke(
            &mut dispatcher,
            "same",
            PROPOSE,
            json!({"model_key":"local/X"}),
        )
        .await
        .unwrap();
        assert_eq!(same, json!({"status":"no_change"}));

        let proposed = invoke(
            &mut dispatcher,
            "propose",
            PROPOSE,
            json!({"model_key":"local/Y"}),
        )
        .await
        .unwrap();
        assert_eq!(proposed["status"], "pending");
        assert_eq!(proposed["to"], "local/Y");
        let id = proposed["proposal_id"].clone();
        // The provider repeated the call: the same receipt, no second proposal.
        let repeated = invoke(
            &mut dispatcher,
            "propose",
            PROPOSE,
            json!({"model_key":"local/Y"}),
        )
        .await
        .unwrap();
        assert_eq!(repeated["proposal_id"], id);
        let busy = invoke(
            &mut dispatcher,
            "second",
            PROPOSE,
            json!({"model_key":"local/Y"}),
        )
        .await
        .unwrap_err();
        assert!(busy.to_string().starts_with("busy:"), "{busy}");

        // The model cannot decide: no schema takes a decision, and the
        // proposal stays pending until the client resolves it.
        let pending = invoke(&mut dispatcher, "status", STATUS, json!({"proposal_id":id}))
            .await
            .unwrap();
        assert_eq!(pending["status"], "pending");
        assert_eq!(dispatcher.session_projection().next_model, None);

        let proposals = dispatcher.next_model().clone();
        let shown = proposals.latest().unwrap();
        let accepted = proposals
            .resolve(&shown.proposal_id, ProposalDecision::Accept, None)
            .unwrap();
        assert_eq!(accepted.status, ProposalStatus::Accepted);
        let read = invoke(
            &mut dispatcher,
            "status-2",
            STATUS,
            json!({"proposal_id":id}),
        )
        .await
        .unwrap();
        assert_eq!(read["status"], "accepted");
        assert_eq!(
            dispatcher.session_projection().next_model.as_deref(),
            Some("local/Y")
        );
    }

    #[tokio::test]
    async fn hidden_targets_and_extra_arguments_are_refused() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let mut dispatcher = dispatcher(&workspace, origin(ClientKind::Desktop, ControlMode::Once));
        for hidden in ["other/Z", "local/missing"] {
            let refused = invoke(
                &mut dispatcher,
                hidden,
                PROPOSE,
                json!({"model_key":hidden}),
            )
            .await
            .unwrap_err();
            assert!(refused.to_string().starts_with("not_found:"), "{refused}");
            // The refusal does not reveal what the catalog holds.
            assert!(!refused.to_string().contains("local/Y"));
        }
        for (name, arguments) in [
            (LIST, json!({"provider":"other"})),
            (PROPOSE, json!({"model_key":"local/Y", "trusted":true})),
            (PROPOSE, json!({"model_key":"local/Y", "seconds":86400})),
            (STATUS, json!({"proposal_id":"proposal-1", "session":"2"})),
        ] {
            assert!(
                invoke(&mut dispatcher, "extra", name, arguments.clone())
                    .await
                    .is_err(),
                "{name} {arguments}"
            );
        }
        assert_eq!(dispatcher.next_model().latest(), None);
        let unknown = invoke(
            &mut dispatcher,
            "status",
            STATUS,
            json!({"proposal_id":"proposal-1"}),
        )
        .await
        .unwrap_err();
        assert!(unknown.to_string().starts_with("not_found:"), "{unknown}");
    }

    #[tokio::test]
    async fn the_choice_is_off_unless_the_launch_enables_it_for_an_operator() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        for (client, control, worker) in [
            (ClientKind::Cli, ControlMode::Inspect, false),
            (ClientKind::Cli, ControlMode::Off, false),
            (ClientKind::Headless, ControlMode::Once, false),
            (ClientKind::Unknown, ControlMode::Once, false),
            (ClientKind::Desktop, ControlMode::Once, true),
        ] {
            let mut dispatcher = dispatcher(&workspace, origin(client, control));
            if worker {
                dispatcher = dispatcher.local_only();
            }
            assert_eq!(advertised(&dispatcher), [""; 0], "{client:?} {control:?}");
            let found = invoke(
                &mut dispatcher,
                "search",
                "tool_search",
                json!({"names":[PROPOSE]}),
            )
            .await
            .unwrap();
            assert_eq!(found["unavailable"], json!([PROPOSE]));
            for (name, arguments) in [
                (LIST, json!({})),
                (PROPOSE, json!({"model_key":"local/Y"})),
                (STATUS, json!({"proposal_id":"proposal-1"})),
            ] {
                let refused = invoke(&mut dispatcher, "direct", name, arguments)
                    .await
                    .unwrap_err();
                assert!(
                    refused.to_string().starts_with("unavailable:"),
                    "{client:?} {control:?} {name}: {refused}"
                );
            }
            assert_eq!(dispatcher.next_model().latest(), None);
        }
    }
}
