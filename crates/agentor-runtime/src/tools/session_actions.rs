use std::error::Error;

use agentor_core::{PermissionAction, PermissionPolicy, WorkspaceTrust};
use agentor_model::ToolDefinition;
use agentor_storage::SessionId;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::journal::{ExternalActions, Journal};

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
        "description": "Omit session to list project sessions. Specify session to inspect recent same-process tool events, saved tool quality and journal actions, newest first. Events are observations, not proof of liveness. Compare worker goal [id, revision] to current_goal. No transcript or command output. Pass next_before_id as before_id for older actions.",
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

    let root = scope.workspace_root();
    let path = root.as_path().join(crate::project_data::SESSION_PATH);
    if scope.project_owner(&path).is_none() || path.canonicalize()? != path {
        return Err("session_actions requires the project journal".into());
    }
    let Some(session) = &request.session else {
        let ids = Journal::list(&path, root)?;
        let saved: Vec<_> = ids.iter().map(SessionId::as_str).collect();
        return Ok(json!({"saved":saved,"recent":recent(&path,None)}));
    };
    let id = SessionId::new(session)?;
    let quality = Journal::tool_quality(&path, &id, root)?;
    let goal = Journal::saved_goal(&path, &id, root)?.map(|g| (g.id, g.revision));
    let mut matches = Journal::external_actions(&path, &id, root)?
        .into_iter()
        .rev()
        .filter(|a| {
            request
                .before_id
                .is_none_or(|b| a.id.cast_unsigned() < b.get())
        })
        .filter(|a| request.executor.is_none() || request.executor == a.executor);
    let mut actions = Vec::new();
    let mut last = None;
    for a in matches.by_ref().take(PAGE) {
        last = Some(a.id);
        let mut entry = serde_json::to_value(a.status)?;
        entry["id"] = json!(a.id);
        entry["kind"] = json!(a.kind);
        if matches!(
            a.kind,
            super::super::journal::ExternalActionKind::Exec
                | super::super::journal::ExternalActionKind::Shell
        ) && let Some(call) = a.tool_call_id
        {
            entry["tool_call_id"] = json!(call);
        }
        entry["parent_id"] = json!(a.parent_id);
        entry["executor"] = json!(a.executor);
        entry["goal"] = json!(a.goal);
        entry["publication"] = json!(a.publication);
        actions.push(entry);
    }
    let next = matches.next().and(last);
    Ok(
        json!({"session":session,"current_goal":goal,"actions":actions,"next_before_id":next,
        "recent":recent(&path,Some(session)),"quality":quality}),
    )
}

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Instant,
};

struct Event {
    database: PathBuf,
    session: SessionId,
    at: Instant,
    data: Value,
}

// Bounded, process-local observations; never retain arbitrary tool arguments or output.
static EVENTS: Mutex<VecDeque<Event>> = Mutex::new(VecDeque::new());

pub(crate) fn record(scope: &ExternalActions, call: &agentor_model::ToolCall, ok: Option<bool>) {
    let database = scope
        .workspace_root()
        .as_path()
        .join(crate::project_data::SESSION_PATH);
    let Some(session) = scope.project_owner(&database) else {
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
    let data = json!({"session":session.as_str(),"tool":name,"worker":worker,"ok":ok,"goal":scope.goal_reference()});
    if let Ok(mut events) = EVENTS.lock() {
        if events.len() == 512 {
            events.pop_front();
        }
        events.push_back(Event {
            database,
            session,
            at: Instant::now(),
            data,
        });
    }
}

fn recent(path: &Path, session: Option<&str>) -> Vec<Value> {
    let Ok(events) = EVENTS.lock() else {
        return Vec::new();
    };
    let mut seen = std::collections::HashSet::new();
    events
        .iter()
        .rev()
        .filter(|e| {
            e.database == path
                && match session {
                    Some(id) => e.session.as_str() == id,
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
    use crate::journal::ExternalActionStatus;
    use agentor_workspace::WorkspaceRoot;

    #[test]
    fn session_actions_read_another_session_without_replies() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let root = WorkspaceRoot::new(dir.path())?;
        let path = root.as_path().join(crate::project_data::SESSION_PATH);
        std::fs::create_dir_all(path.parent().unwrap())?;
        let source = Journal::open(path.clone(), "1", root.clone())?;
        let observer = Journal::open(path, "2", root)?;
        let scope = source.operation_scope();
        for _ in 0..=PAGE {
            scope.begin_agent("backend", None)?.finish_result(
                ExternalActionStatus::Completed,
                Some("private reply".into()),
            )?;
        }
        scope
            .begin_agent("other", None)?
            .finish_result(ExternalActionStatus::Completed, None)?;
        let observer = observer.operation_scope();
        let call = agentor_model::ToolCall {
            id: "x".into(),
            name: "agent_accept".into(),
            arguments: serde_json::from_value(json!({"id":"backend","extra":"private reply"}))?,
        };
        record(&scope, &call, None);
        let list = read(&observer, json!({}))?;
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
        Ok(())
    }
}
