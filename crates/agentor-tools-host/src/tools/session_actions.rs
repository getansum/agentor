use std::error::Error;

use agentor_core::{PermissionAction, PermissionPolicy, WorkspaceTrust};
use agentor_model::ToolDefinition;
use serde::Deserialize;
use serde_json::{Value, json};

use agentor_session_store::{ExternalAction, ExternalActions};

pub(super) const NAME: &str = "session_actions";
const PAGE: usize = 25;

pub(super) fn available(policy: PermissionPolicy, local_only: bool) -> bool {
    !local_only
        && policy.workspace_trust() == WorkspaceTrust::Trusted
        && super::allows(policy, PermissionAction::ReadProject)
}

pub(super) fn definition() -> serde_json::Result<ToolDefinition> {
    serde_json::from_value(json!({
        "name": NAME,
        "description": "Omit session to list project sessions. Specify session to inspect recent same-process tool events, saved tool quality and recorded actions, newest first. Events are observations, not proof of liveness. Compare worker goal [id, revision] to current_goal. No transcript or command output. Pass next_before_id as before_id for older actions.",
        "parameters": {"type":"object", "additionalProperties":false, "required":[],
            "properties": {
                "session":{"type":"string", "minLength":1},
                "executor":{"type":"string", "description":"Optional worker ID, e.g. backend"},
                "before_id":{"type":"integer", "minimum":1}
            }
        }
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    session: Option<String>,
    executor: Option<String>,
    before_id: Option<std::num::NonZeroU64>,
}

pub(super) fn read(scope: &ExternalActions, args: Value) -> Result<Value, Box<dyn Error>> {
    let request: Request = serde_json::from_value(args)?;

    let owner = scope.tape();
    let root = owner
        .project_root()?
        .ok_or("session_actions requires the project session")?;
    let project = root.as_path();
    let Some(session) = &request.session else {
        let saved = owner.project_sessions()?;
        return Ok(json!({"saved":saved,"recent":recent(project,None)}));
    };
    let tape = agentor_storage::SessionId::new(session.as_str())
        .ok()
        .map(|session| owner.session(&session))
        .transpose()?
        .flatten()
        .ok_or("no such session in this project")?;
    let goal = tape.goal()?.map(|goal| (goal.id, goal.revision));
    let quality = agentor_session_store::quality::of_tape(&tape)?;
    let recorded = ExternalActions::new(tape).actions()?;
    let number = |id: &agentor_protocol::AttemptId| {
        recorded
            .iter()
            .find(|action| action.id == *id)
            .map(ExternalAction::number)
    };
    let mut matches = recorded
        .iter()
        .rev()
        .filter(|a| {
            request
                .before_id
                .is_none_or(|b| a.number().cast_unsigned() < b.get())
        })
        .filter(|a| request.executor.is_none() || request.executor == a.executor);
    let mut actions = Vec::new();
    let mut last = None;
    for a in matches.by_ref().take(PAGE) {
        last = Some(a.number());
        let mut entry = serde_json::to_value(a.status)?;
        entry["id"] = json!(a.number());
        entry["kind"] = json!(a.kind);
        if matches!(
            a.kind,
            agentor_session_store::ExternalActionKind::Exec
                | agentor_session_store::ExternalActionKind::Shell
        ) && let Some(call) = &a.tool_call_id
        {
            entry["tool_call_id"] = json!(call);
        }
        entry["parent_id"] = json!(a.parent_id.as_ref().and_then(number));
        entry["executor"] = json!(a.executor);
        entry["goal"] = json!(a.goal);
        entry["publication"] = json!(a.publication);
        actions.push(entry);
    }
    let next = matches.next().and(last);
    Ok(
        json!({"session":session,"current_goal":goal,"actions":actions,"next_before_id":next,
        "recent":recent(project,Some(session)),"quality":quality}),
    )
}

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Instant,
};

struct Event {
    project: PathBuf,
    session: String,
    at: Instant,
    data: Value,
}

// Bounded, process-local observations; never retain arbitrary tool arguments or output.
static EVENTS: Mutex<VecDeque<Event>> = Mutex::new(VecDeque::new());

/// Remembers a tool event of a project session for the coordinator's
/// `session_actions` view. A conversation without a working root has no
/// project to observe it from.
pub fn record(scope: &ExternalActions, call: &agentor_model::ToolCall, ok: Option<bool>) {
    let Ok(Some(root)) = scope.tape().project_root() else {
        return;
    };
    let Ok(Some(session)) = scope.tape().session_name() else {
        return;
    };
    let worker = matches!(
        call.name.as_str(),
        "agent_start"
            | "agent_accept"
            | "agent_publish"
            | "agent_status"
            | "agent_wait"
            | "agent_diff"
    )
    .then(|| call.arguments.get("id").and_then(Value::as_str))
    .flatten()
    .filter(|s| s.len() <= 64);
    let name = call.name.get(..call.name.len().min(80)).unwrap_or("other");
    let data = json!({"session":session,"tool":name,"worker":worker,"ok":ok,"goal":scope.goal_reference()});
    if let Ok(mut events) = EVENTS.lock() {
        if events.len() == 512 {
            events.pop_front();
        }
        events.push_back(Event {
            project: root.as_path().to_owned(),
            session,
            at: Instant::now(),
            data,
        });
    }
}

fn recent(project: &Path, session: Option<&str>) -> Vec<Value> {
    let Ok(events) = EVENTS.lock() else {
        return Vec::new();
    };
    let mut seen = std::collections::HashSet::new();
    events
        .iter()
        .rev()
        .filter(|e| {
            e.project == project
                && match session {
                    Some(id) => e.session == id,
                    None => seen.insert(e.session.as_str()),
                }
        })
        .take(PAGE)
        .map(|e| {
            let mut data = e.data.clone();
            data["age_ms"] = json!(e.at.elapsed().as_millis());
            data
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_session_store::{ExternalActionStatus, SessionTape};
    use agentor_storage::{EnvironmentRoot, GitContext};
    use agentor_workspace::WorkspaceRoot;

    #[test]
    fn session_actions_read_another_session_without_replies() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project)?;
        let root = WorkspaceRoot::new(&project)?;
        let store = agentor_session_store::SharedEnvironment::new(
            EnvironmentRoot::at(dir.path().join("environment")).initialize()?,
        );
        let session = |id: &str| -> Result<ExternalActions, Box<dyn Error>> {
            Ok(ExternalActions::new(SessionTape::in_workspace(
                store.clone(),
                &agentor_storage::SessionId::new(id)?,
                &root,
                GitContext::None,
            )?))
        };
        let scope = session("1")?;
        let observer = session("2")?;
        for _ in 0..=PAGE {
            scope.begin_agent("backend", None, None)?.finish_worker(
                ExternalActionStatus::Completed,
                Some("private reply".into()),
                None,
            )?;
        }
        scope
            .begin_agent("other", None, None)?
            .finish(ExternalActionStatus::Completed)?;
        let call = agentor_model::ToolCall {
            id: "x".into(),
            name: "agent_accept".into(),
            arguments: serde_json::from_value(json!({"id":"backend","extra":"private reply"}))?,
        };
        record(&scope, &call, None);
        let list = read(&observer, json!({}))?;
        assert_eq!(list["saved"], json!(["2", "1"]));
        assert_eq!(list["recent"][0]["session"], "1");
        record(&scope, &call, Some(false));
        let mut args = json!({"session":"1","executor":"backend"});
        let first = read(&observer, args.clone())?;
        assert_eq!(first["actions"].as_array().unwrap().len(), PAGE);
        assert_eq!(first["actions"][0]["executor"], "backend");
        assert_eq!(first["recent"][0]["ok"], false);
        assert_eq!(first["recent"][0]["worker"], "backend");
        assert!(!first.to_string().contains("private reply"));
        args["before_id"] = first["next_before_id"].clone();
        let second = read(&observer, args)?;
        assert_eq!(second["actions"].as_array().unwrap().len(), 1);
        assert!(second["next_before_id"].is_null());
        assert!(read(&observer, json!({"session":"missing"})).is_err());
        Ok(())
    }
}
