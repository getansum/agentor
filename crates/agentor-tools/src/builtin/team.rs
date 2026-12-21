//! Model adapter for the typed mailbox and board operations.

use std::collections::BTreeSet;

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
    #[error("{0}{hint}", hint = team_hint(.0))]
    Team(#[from] TeamError),
    #[error("team_send requires exactly one of to (instance ID) or recipient (coordinator)")]
    Address,
    #[error(
        "parent is unknown in this mailbox; use recipient=coordinator or to with a known instance ID"
    )]
    UnknownParent,
}

impl CoordinationToolError {
    /// Stable code and recovery hint for model-facing tool errors.
    pub fn diagnostic(&self) -> Option<Value> {
        let (code, hint) = match self {
            Self::Team(error) => team_diagnostic(error)?,
            Self::Address => ("invalid_recipient", ADDRESS_HINT),
            Self::UnknownParent => ("unknown_recipient", ADDRESS_HINT),
            Self::Arguments(_) => return None,
        };
        let message = match self {
            Self::Team(error) => error.to_string(),
            _ => self.to_string(),
        };
        Some(json!({"error": message, "code": code, "hint": hint}))
    }
}

const ADDRESS_HINT: &str = "Use recipient=coordinator or to with a known instance ID";

fn team_hint(error: &TeamError) -> String {
    team_diagnostic(error).map_or_else(String::new, |(_, hint)| format!("; {hint}"))
}

fn team_diagnostic(error: &TeamError) -> Option<(&'static str, &'static str)> {
    Some(match error {
        TeamError::UnknownMember(_) => ("unknown_recipient", ADDRESS_HINT),
        TeamError::UnknownWorkItem(_) => ("unknown_item", "Check the exact item ID in team_board"),
        TeamError::Blocked { .. } => (
            "item_blocked",
            "Complete the dependency before claiming the item",
        ),
        TeamError::WrongRequirement(_) => (
            "wrong_workflow",
            "Check requirement in team_board. For implementation the coordinator uses agent_start with item, not team_claim",
        ),
        TeamError::WorkItemUnavailable(_) => (
            "item_unavailable",
            "Check status and assignee in team_board. Only open items can be claimed. To reopen stopped, unpublished work, the coordinator uses team_rework with item and former assignee id",
        ),
        _ => return None,
    })
}

const SEND: &str = "team_send";
const RECEIVE: &str = "team_receive";
const MEMBERS: &str = "team_members";
const BOARD: &str = "team_board";
const CLAIM: &str = "team_claim";
const SUBMIT: &str = "team_submit";
const FINISH: &str = "team_finish";
const BOARD_PAGE_BYTES: usize = 32 * 1024;
const BOARD_PAGE_ITEMS: usize = 32;

/// Definitions to advertise only on sessions with a bound mailbox.
pub fn definitions() -> [ToolDefinition; 7] {
    [
        definition(
            SEND,
            "Send a direct message. Use exactly one of to (literal instance ID) or recipient (coordinator).",
            &["body"],
            json!({"to": {"type": "string"}, "recipient": {"type":"string","enum":["coordinator"]}, "body": {"type": "string"}}),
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
            "Read the shared goal and work board. Continue at next_offset; pass an exact item ID for complete details when review_required is true.",
            &[],
            json!({"item":{"type":"string"},"offset":{"type":"integer","minimum":0}}),
        ),
        definition(
            CLAIM,
            "Claim open research or manual work after dependencies complete. For implementation the coordinator uses agent_start with item. To reopen stopped, unpublished work ask the coordinator for team_rework.",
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
            let to = match (args.to, args.recipient) {
                (Some(id), None) => AgentInstanceId(id),
                (None, Some(Recipient::Coordinator)) => team.coordinator().clone(),
                // Team membership alone does not establish a parent relationship.
                (None, Some(Recipient::Parent)) => {
                    return Err(CoordinationToolError::UnknownParent);
                }
                _ => return Err(CoordinationToolError::Address),
            };
            team.send_direct(DirectMessage {
                from: actor.clone(),
                to,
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
            let args: BoardArgs = arguments(call)?;
            let goal = team.current_goal()?;
            let render = |items| board_page(team.goal(), goal, items, &args);
            if actor == team.coordinator() {
                team.present_board_page(actor, render)?
            } else {
                render(team.work_items()?).0
            }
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
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BoardArgs {
    item: Option<String>,
    #[serde(default)]
    offset: usize,
}

fn board_page(
    goal: &str,
    current_goal: Option<agentor_agents::WorkGoal>,
    board: Vec<WorkItem>,
    args: &BoardArgs,
) -> (Value, BTreeSet<WorkItemId>) {
    let mut items = Vec::new();
    let mut presented = BTreeSet::new();
    let mut next = args.offset;
    let mut remaining = BOARD_PAGE_BYTES;
    let mut pending = board
        .into_iter()
        .filter(|item| args.item.as_ref().is_none_or(|id| &item.spec.id.0 == id))
        .skip(args.offset)
        .peekable();
    while items.len() < BOARD_PAGE_ITEMS {
        let Some(item) = pending.next() else { break };
        let stale = item.goal != current_goal;
        let id = item.spec.id.clone();
        let mut row = work_item(item);
        row["stale"] = json!(stale);
        let full = args.item.is_some() || row.to_string().len() < BOARD_PAGE_BYTES;
        if !full {
            row = json!({"id":id.0,"status":row["status"],"assignee":row["assignee"],
                "goal":row["goal"],"stale":stale,"requirement":row["requirement"],
                "review_required":true});
        }
        let size = row.to_string().len() + 1;
        if args.item.is_none() && size > remaining && !items.is_empty() {
            return (
                json!({"goal":goal,"current_goal":current_goal,"items":items,"next_offset":next}),
                presented,
            );
        }
        remaining = remaining.saturating_sub(size);
        if full {
            presented.insert(id);
        }
        next += 1;
        items.push(row);
    }
    let mut output = json!({"goal":goal,"current_goal":current_goal,"items":items});
    if pending.peek().is_some() {
        output["next_offset"] = json!(next);
    }
    (output, presented)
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
    to: Option<String>,
    recipient: Option<Recipient>,
    body: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Recipient {
    Coordinator,
    Parent,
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

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_agents::{AgentProfileId, Member, TeamId, WorkItemSpec, WorkRequirement};

    fn member(id: &str) -> Member {
        Member {
            instance_id: AgentInstanceId(id.into()),
            profile_id: AgentProfileId("test".into()),
            identity_id: None,
        }
    }

    fn call(name: &str, args: Value) -> ToolCall {
        ToolCall {
            id: "call".into(),
            name: name.into(),
            arguments: args.as_object().unwrap().clone(),
        }
    }

    #[test]
    fn logical_recipient_never_guesses_or_overrides_literal_ids() {
        let team = Team::new(TeamId("team".into()), "goal".into(), member("lead"));
        for name in ["worker", "coordinator", "parent"] {
            team.add_member(member(name)).unwrap();
        }
        let worker = member("worker").instance_id;
        let send = |args| invoke(&team, &worker, &call(SEND, args));
        send(json!({"recipient":"coordinator","body":"logical"})).unwrap();
        send(json!({"to":"coordinator","body":"literal"})).unwrap();
        let message = team.receive_direct(team.coordinator()).unwrap().unwrap();
        assert_eq!(message.body, "logical");
        assert_eq!(message.from, worker);
        assert_eq!(
            team.receive_direct(&member("coordinator").instance_id)
                .unwrap()
                .unwrap()
                .body,
            "literal"
        );
        for args in [
            json!({"recipient":"parent","body":"no"}),
            json!({"to":"parent","recipient":"coordinator","body":"no"}),
            json!({"body":"no"}),
            json!({"to":"outside","body":"no"}),
        ] {
            let err = send(args).unwrap_err();
            assert!(
                err.diagnostic().unwrap()["hint"]
                    .as_str()
                    .unwrap()
                    .contains("recipient=coordinator")
            );
        }
        for member in team.members().unwrap() {
            assert!(team.peek_direct(&member.instance_id).unwrap().is_none());
        }
    }

    #[test]
    fn claim_errors_explain_the_workflow_without_reassigning_work() {
        let team = Team::new(TeamId("team".into()), "goal".into(), member("lead"));
        let item = WorkItemId("task".into());
        team.add_work_item(WorkItemSpec {
            id: item.clone(),
            expected_result: "check".into(),
            dependencies: BTreeSet::new(),
        })
        .unwrap();
        let claim = || {
            invoke(
                &team,
                team.coordinator(),
                &call(CLAIM, json!({"item":"task"})),
            )
        };
        claim().unwrap();
        let err = claim().unwrap_err().diagnostic().unwrap();
        assert_eq!(err["code"], "item_unavailable");
        assert!(err["hint"].as_str().unwrap().contains("team_rework"));
        assert_eq!(
            team.work_item(&item).unwrap().status,
            WorkStatus::Assigned(team.coordinator().clone())
        );
    }

    #[test]
    fn only_whole_board_rows_count_as_presented_research() {
        let lead = member("lead");
        let lead_id = lead.instance_id.clone();
        let researcher = member("researcher");
        let researcher_id = researcher.instance_id.clone();
        let team = Team::new(TeamId("team".into()), "goal".into(), lead);
        team.add_member(researcher).unwrap();
        let large = "x".repeat(BOARD_PAGE_BYTES);
        for (id, findings) in [
            ("a", "a".repeat(BOARD_PAGE_BYTES / 2)),
            ("b", "b".repeat(BOARD_PAGE_BYTES / 2)),
            ("c", large.clone()),
        ] {
            let id = WorkItemId(id.into());
            team.add_required_work_item(
                WorkItemSpec {
                    id: id.clone(),
                    expected_result: "research".into(),
                    dependencies: BTreeSet::new(),
                },
                WorkRequirement::Research,
            )
            .unwrap();
            team.claim_work_item(&researcher_id, &id).unwrap();
            team.finish_work_item(&researcher_id, &id, WorkOutcome::Completed, vec![findings])
                .unwrap();
        }
        let board = |args: Value| {
            invoke(
                &team,
                &lead_id,
                &ToolCall {
                    id: "board".into(),
                    name: BOARD.into(),
                    arguments: args.as_object().unwrap().clone(),
                },
            )
            .unwrap()
            .unwrap()
        };
        let accept =
            |id: &str| team.accept_research(&lead_id, &WorkItemId(id.into()), &researcher_id);
        let head = board(json!({}));
        assert_eq!(head["items"].as_array().unwrap().len(), 1);
        assert_eq!(head["items"][0]["id"], "a");
        assert_eq!(
            accept("b"),
            Err(TeamError::ReviewRequired(WorkItemId("b".into())))
        );
        let tail = board(json!({"offset":head["next_offset"]}));
        assert_eq!(tail["items"][0]["id"], "b");
        assert_eq!(tail["items"][1]["id"], "c");
        assert_eq!(tail["items"][1]["review_required"], true);
        assert_eq!(
            accept("c"),
            Err(TeamError::ReviewRequired(WorkItemId("c".into())))
        );
        assert_eq!(
            board(json!({"item":"c"}))["items"][0]["artifacts"][0],
            large
        );
        for item in ["a", "b", "c"] {
            assert_eq!(accept(item), Ok(()));
        }
    }
}
