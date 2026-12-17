//! Model adapter for the typed mailbox and board operations.

use agentor_agents::{
    AgentInstanceId, DirectMessage, Team, TeamError, WorkItem, WorkItemId, WorkOutcome, WorkStatus,
};
use agentor_model::{ToolCall, ToolDefinition};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};

#[derive(Debug, thiserror::Error)]
pub enum CoordinationToolError {
    #[error("invalid coordination tool arguments: {0}")]
    Arguments(#[from] serde_json::Error),
    #[error(transparent)]
    Team(#[from] TeamError),
}

const SEND: &str = "team_send";
const RECEIVE: &str = "team_receive";
const MEMBERS: &str = "team_members";
const BOARD: &str = "team_board";
const CLAIM: &str = "team_claim";
const FINISH: &str = "team_finish";

/// Definitions to advertise only on sessions with a bound mailbox.
pub fn definitions() -> [ToolDefinition; 6] {
    [
        definition(
            SEND,
            "Send a direct message to another team member by instance ID.",
            &["to", "body"],
            json!({"to": {"type": "string"}, "body": {"type": "string"}}),
        ),
        definition(
            RECEIVE,
            "Read and remove your oldest team message.",
            &[],
            json!({}),
        ),
        definition(
            MEMBERS,
            "List team members and their instance IDs.",
            &[],
            json!({}),
        ),
        definition(
            BOARD,
            "Read the shared goal and work board.",
            &[],
            json!({}),
        ),
        definition(
            CLAIM,
            "Claim an open work item whose dependencies are complete.",
            &["item"],
            json!({"item": {"type": "string"}}),
        ),
        definition(
            FINISH,
            "Complete or fail a work item assigned to you.",
            &["item", "outcome"],
            json!({"item": {"type": "string"},
                       "outcome": {"type": "string", "enum": ["completed", "failed"]},
                       "artifacts": {"type": "array", "items": {"type": "string"}}}),
        ),
    ]
}

/// Dispatches a coordination tool as this member. Returns `Ok(None)` for
/// ordinary session tools so the normal dispatcher can handle them.
pub fn invoke(
    team: &Team,
    actor: &AgentInstanceId,
    call: &ToolCall,
) -> Result<Option<Value>, CoordinationToolError> {
    let result = match call.name.as_str() {
        SEND => {
            let args: SendArgs = arguments(call)?;
            team.send_direct(DirectMessage {
                from: actor.clone(),
                to: AgentInstanceId(args.to),
                body: args.body,
            })?;
            json!({"sent": true})
        }
        RECEIVE => {
            let _: NoArgs = arguments(call)?;
            let message = team.receive_direct(actor)?.map(
                |message| json!({"from": message.from.0, "to": message.to.0, "body": message.body}),
            );
            json!({"message": message})
        }
        MEMBERS => {
            let _: NoArgs = arguments(call)?;
            let members: Vec<_> = team
                .members()?
                .into_iter()
                .map(|member| {
                    json!({
                        "instance_id": member.instance_id.0, "profile_id": member.profile_id.0,
                        "identity_id": member.identity_id.map(|id| id.0),
                    })
                })
                .collect();
            json!({"self": actor.0, "coordinator": team.coordinator().0, "members": members})
        }
        BOARD => {
            let _: NoArgs = arguments(call)?;
            let goal = team.current_goal()?;
            let items: Vec<_> = team
                .work_items()?
                .into_iter()
                .map(|item| {
                    let stale = item.goal != goal;
                    let mut output = work_item(item);
                    output["stale"] = json!(stale);
                    output
                })
                .collect();
            json!({"goal": team.goal(), "current_goal": goal, "items": items})
        }
        CLAIM => {
            let args: ClaimArgs = arguments(call)?;
            team.claim_work_item(actor, &WorkItemId(args.item))?;
            json!({"claimed": true})
        }
        FINISH => {
            let args: FinishArgs = arguments(call)?;
            let outcome = match args.outcome {
                Outcome::Completed => WorkOutcome::Completed,
                Outcome::Failed => WorkOutcome::Failed,
            };
            team.finish_work_item(actor, &WorkItemId(args.item), outcome, args.artifacts)?;
            json!({"recorded": true})
        }
        _ => return Ok(None),
    };
    Ok(Some(result))
}
fn work_item(item: WorkItem) -> Value {
    let (status, assignee) = match item.status {
        WorkStatus::Open => ("open", None),
        WorkStatus::Assigned(id) => ("assigned", Some(id.0)),
        WorkStatus::Completed(id) => ("completed", Some(id.0)),
        WorkStatus::Failed(id) => ("failed", Some(id.0)),
    };
    let dependencies: Vec<_> = item.spec.dependencies.into_iter().map(|id| id.0).collect();
    json!({
        "id": item.spec.id.0,
        "expected_result": item.spec.expected_result,
        "dependencies": dependencies,
        "status": status,
        "assignee": assignee,
        "goal": item.goal,
        "artifacts": item.artifacts,
    })
}

fn definition(
    name: &str,
    description: &str,
    required: &[&str],
    properties: Value,
) -> ToolDefinition {
    let parameters = Map::from_iter([
        ("type".into(), json!("object")),
        ("required".into(), json!(required)),
        ("additionalProperties".into(), json!(false)),
        ("properties".into(), properties),
    ]);
    ToolDefinition {
        name: name.into(),
        description: Some(description.into()),
        parameters,
    }
}

fn arguments<T: DeserializeOwned>(call: &ToolCall) -> serde_json::Result<T> {
    serde_json::from_value(Value::Object(call.arguments.clone()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArgs {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendArgs {
    to: String,
    body: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimArgs {
    item: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FinishArgs {
    item: String,
    outcome: Outcome,
    #[serde(default)]
    artifacts: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Completed,
    Failed,
}
