//! The model's side of project settings: read one from the registry and
//! propose a change. The operator decides through the client; no schema here
//! accepts a decision, a project or a key outside the registry.

use std::error::Error;

use agentor_model::ToolDefinition;
use agentor_protocol::{
    ModelSource, SessionOrigin, SessionProjection, SettingError, SettingKey, SettingRequest,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    next_model::Conditions,
    settings::{Proposed, Settings},
};

pub(super) const READ: &str = "setting_read";
pub(super) const PROPOSE: &str = "setting_propose";

pub(super) fn handles(name: &str) -> bool {
    matches!(name, READ | PROPOSE)
}

/// Only the primary agent of a conversation an operator drives, when the
/// launch configuration enables it and the project's settings are reachable.
pub(super) fn available(local_only: bool, origin: &SessionOrigin, settings: &Settings) -> bool {
    !local_only
        && origin.client.is_interactive()
        && origin.control.settles()
        && settings.is_attached()
}

pub(super) fn definitions() -> serde_json::Result<Vec<ToolDefinition>> {
    let keys = SettingKey::ALL.map(SettingKey::as_str);
    serde_json::from_value(json!([
        {
            "name": READ,
            "description": "Read a permanent setting of this project: its contract, the stored value, what the next new conversation would use and why, the latest change, and the state of your own latest proposal. It does not describe the model answering now; session_inspect does.",
            "parameters": {"type":"object", "additionalProperties":false, "required":["key"], "properties":{
                "key":{"type":"string", "enum":keys}
            }}
        },
        {
            "name": PROPOSE,
            "description": "Propose a change of a permanent project setting when the operator asks for one that lasts. Returns at once with the difference the operator must confirm in the client; nothing is saved until then, and your own text or a file is never a decision. A saved value applies to new conversations only. Do not wait for the decision inside this turn.",
            "parameters": {"type":"object", "additionalProperties":false, "required":["key", "operation"], "properties":{
                "key":{"type":"string", "enum":keys},
                "operation":{"type":"string", "enum":["set", "reset", "revert"], "description":"reset removes the project's own value; revert takes back the latest change."},
                "value":{"type":"string", "minLength":1, "description":"Only with set. For conversation.default_model, a key from session_models."},
                "change_id":{"type":"string", "minLength":1, "description":"Only with revert: last_change.change_id from setting_read."}
            }}
        }
    ]))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    key: SettingKey,
}

/// Serves one of the two schemas for the tool call `call`.
pub(super) fn invoke(
    name: &str,
    call: &str,
    mut args: Value,
    projection: &SessionProjection,
    origin: &SessionOrigin,
    settings: &Settings,
) -> Result<Value, Box<dyn Error>> {
    match name {
        READ => {
            let Read { key } = serde_json::from_value(args)?;
            Ok(json!({
                "setting": key.descriptor(),
                "state": settings.read(key)?,
                "proposal": settings.latest(),
            }))
        }
        PROPOSE => {
            // The key selects the setting; the rest is the tagged request.
            let key = args
                .as_object_mut()
                .and_then(|args| args.remove("key"))
                .ok_or("missing key")?;
            let key: SettingKey = serde_json::from_value(key)?;
            let request: SettingRequest = serde_json::from_value(args)?;
            // This turn runs on a one-time model, not under the conversation's
            // own conditions.
            if origin.model.source == ModelSource::Once {
                return Err(SettingError::Busy.into());
            }
            Ok(
                match settings.propose(call, Conditions::of(projection), key, request)? {
                    Proposed::NoChange => json!({"status": "no_change"}),
                    Proposed::Receipt(proposal) => serde_json::to_value(proposal)?,
                },
            )
        }
        _ => Err(format!("unknown tool: {name}").into()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use agentor_core::{DeletionPolicy, PermissionMode, PermissionPolicy, WorkspaceTrust};
    use agentor_model::ToolCall;
    use agentor_protocol::{ClientKind, ControlMode, ModelSelection, ProposalDecision};
    use agentor_tools::Workspace;

    use super::*;
    use crate::{
        settings::tests::Host,
        tools::{Dispatcher, ToolOutput},
    };

    const KEY: &str = "conversation.default_model";

    fn dispatcher(workspace: &Workspace, client: ClientKind, control: ControlMode) -> Dispatcher {
        let policy = PermissionPolicy::new(
            PermissionMode::ReadOnly,
            DeletionPolicy::Deny,
            WorkspaceTrust::Undecided,
        );
        let dispatcher = Dispatcher::new(workspace, policy).with_origin(SessionOrigin {
            client,
            profile: None,
            model: ModelSelection {
                key: Some("local/X".into()),
                source: ModelSource::Default,
            },
            control,
            connection_models: vec!["local/X".into(), "local/Y".into()],
        });
        dispatcher.settings().attach(Arc::new(Host::default()));
        dispatcher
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
    async fn the_model_reads_and_proposes_and_the_operator_saves() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let mut dispatcher = dispatcher(&workspace, ClientKind::Cli, ControlMode::Settings);
        assert_eq!(advertised(&dispatcher), [READ, PROPOSE]);

        let read = invoke(&mut dispatcher, READ, json!({"key":KEY}))
            .await
            .unwrap();
        assert_eq!(read["setting"]["activation"], "new_conversation");
        assert_eq!(read["state"]["stored"], Value::Null);
        assert_eq!(read["state"]["effective"], "local/X");
        assert_eq!(read["proposal"], Value::Null);

        let proposed = invoke(
            &mut dispatcher,
            PROPOSE,
            json!({"key":KEY, "operation":"set", "value":"local/Y"}),
        )
        .await
        .unwrap();
        assert_eq!(proposed["status"], "pending");
        assert_eq!(proposed["preview"]["before"], Value::Null);
        assert_eq!(proposed["preview"]["after"], "local/Y");
        let read = invoke(&mut dispatcher, READ, json!({"key":KEY}))
            .await
            .unwrap();
        assert_eq!(read["state"]["stored"], Value::Null);
        assert_eq!(read["proposal"]["status"], "pending");

        let settings = dispatcher.settings().clone();
        let id = settings.latest().unwrap().proposal_id;
        settings
            .resolve(&id, ProposalDecision::Accept, None)
            .unwrap();
        let read = invoke(&mut dispatcher, READ, json!({"key":KEY}))
            .await
            .unwrap();
        assert_eq!(read["state"]["stored"], "local/Y");
        assert_eq!(read["state"]["source"], "project");
        assert_eq!(read["proposal"]["status"], "applied");
        let change = read["state"]["last_change"]["change_id"].clone();
        let revert = invoke(
            &mut dispatcher,
            PROPOSE,
            json!({"key":KEY, "operation":"revert", "change_id":change}),
        )
        .await
        .unwrap();
        assert_eq!(revert["preview"]["after"], Value::Null);
        assert_eq!(revert["preview"]["reverts"], change);
    }

    #[tokio::test]
    async fn unknown_keys_values_and_arguments_are_refused() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let mut dispatcher = dispatcher(&workspace, ClientKind::Desktop, ControlMode::Settings);
        for (name, arguments) in [
            (READ, json!({"key":"provider.api_key"})),
            (READ, json!({"key":KEY, "project":"other"})),
            (PROPOSE, json!({"key":KEY, "operation":"set"})),
            (
                PROPOSE,
                json!({"key":KEY, "operation":"set", "value":"other/Z"}),
            ),
            (
                PROPOSE,
                json!({"key":KEY, "operation":"set", "value":"local/Y", "confirmed":true}),
            ),
            (
                PROPOSE,
                json!({"key":KEY, "operation":"reset", "value":"local/Y"}),
            ),
            (
                PROPOSE,
                json!({"key":KEY, "operation":"revert", "change_id":"unknown"}),
            ),
        ] {
            assert!(
                invoke(&mut dispatcher, name, arguments.clone())
                    .await
                    .is_err(),
                "{name} {arguments}"
            );
        }
        assert_eq!(dispatcher.settings().latest(), None);
    }

    #[tokio::test]
    async fn settings_need_their_own_mode_and_an_operator() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        for (client, control, worker) in [
            (ClientKind::Cli, ControlMode::Once, false),
            (ClientKind::Cli, ControlMode::Off, false),
            (ClientKind::Headless, ControlMode::Settings, false),
            (ClientKind::Desktop, ControlMode::Settings, true),
        ] {
            let mut dispatcher = dispatcher(&workspace, client, control);
            if worker {
                dispatcher = dispatcher.local_only();
            }
            assert_eq!(advertised(&dispatcher), [""; 0], "{client:?} {control:?}");
            for (name, arguments) in [
                (READ, json!({"key":KEY})),
                (PROPOSE, json!({"key":KEY, "operation":"reset"})),
            ] {
                let refused = invoke(&mut dispatcher, name, arguments).await.unwrap_err();
                assert!(refused.to_string().starts_with("unavailable:"), "{refused}");
            }
        }
    }
}
