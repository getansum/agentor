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
const SUBMIT: &str = "team_submit";
const FINISH: &str = "team_finish";

/// Definitions to advertise only on sessions with a bound mailbox.
pub fn definitions() -> [ToolDefinition; 7] {
    [
        definition(
            SEND,
            "Send a direct message to another team member by instance ID.",
            &["to", "body"],
            json!({"to": {"type": "string"}, "body": {"type": "string"}}),
        ),
        definition(
            RECEIVE,
            "Read and remove your oldest team message. Set batch:true to collect up to 8 FIFO messages and remaining count. Review findings before verification.",
            &[],
            json!({"batch":{"type":"boolean"}}),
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
            "Claim ready research or manual work. For implementation use agent_start with item.",
            &["item"],
            json!({"item": {"type": "string"}}),
        ),
        definition(
            SUBMIT,
            "Submit claimed research findings or source references for coordinator review. Implementation submits automatically.",
            &["item", "artifacts"],
            json!({"item":{"type":"string"}, "artifacts":{"type":"array","minItems":1,"items":{"type":"string"}}}),
        ),
        definition(
            FINISH,
            "Submit research for coordinator review (outcome completed, include findings in artifacts), finish manual work, or report failure. Implementation submits automatically.",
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
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Receive {
                #[serde(default)]
                batch: bool,
            }
            let batch = arguments::<Receive>(call)?.batch;
            let delivery = team.reserve_mail(actor, batch)?;
            let mut data = if batch {
                json!({"messages":delivery.messages, "remaining":delivery.remaining})
            } else {
                json!({"message":delivery.messages.first()})
            };
            if let Some(id) = delivery.id {
                data["delivery"] = json!(id);
            }
            data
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
            let board = if actor == team.coordinator() {
                team.review_board(actor)?
            } else {
                team.work_items()?
            };
            let items: Vec<_> = board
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
        SUBMIT => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Submit {
                item: String,
                artifacts: Vec<String>,
            }
            let args: Submit = arguments(call)?;
            let item = WorkItemId(args.item);
            if team.work_item(&item)?.requirement != agentor_agents::WorkRequirement::Research {
                return Err(TeamError::WrongRequirement(item).into());
            }
            team.finish_work_item(actor, &item, WorkOutcome::Completed, args.artifacts)?;
            json!({"status":"submitted"})
        }
        FINISH => {
            let args: FinishArgs = arguments(call)?;
            let outcome = match args.outcome {
                Outcome::Completed => WorkOutcome::Completed,
                Outcome::Failed => WorkOutcome::Failed,
            };
            let item = WorkItemId(args.item);
            team.finish_work_item(actor, &item, outcome, args.artifacts)?;
            json!({"recorded": true, "status": work_item(team.work_item(&item)?)["status"]})
        }
        _ => return Ok(None),
    };
    Ok(Some(result))
}
fn work_item(item: WorkItem) -> Value {
    let (status, assignee) = match item.status {
        WorkStatus::Open => ("open", None),
        WorkStatus::Assigned(id) => ("assigned", Some(id.0)),
        WorkStatus::Submitted(id) => ("submitted", Some(id.0)),
        WorkStatus::Completed(id) => ("completed", Some(id.0)),
        WorkStatus::Failed(id) => ("failed", Some(id.0)),
    };
    let dependencies: Vec<_> = item.spec.dependencies.into_iter().map(|id| id.0).collect();
    json!({
        "id": item.spec.id.0,
        "expected_result": item.spec.expected_result,
        "requirement": item.requirement,
        "dependencies": dependencies,
        "status": status,
        "assignee": assignee,
        "goal": item.goal,
        "artifacts": item.artifacts,
        "check_ids": item.check_ids,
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
