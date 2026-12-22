//! Instance-scoped team mailbox: the actor identity comes from the endpoint,
//! never from a tool argument.

use std::sync::Arc;

use agentor_agents::{
    AgentInstanceId, DirectMessage, Member, Team, TeamError, WorkItem, WorkItemId, WorkOutcome,
};
pub use agentor_tools::builtin::team::CoordinationToolError;

/// Instance-scoped inbox, outbox and work-board operations. The actor identity
/// comes from the endpoint rather than a command argument.
#[derive(Clone)]
pub struct AgentMailbox {
    team: Arc<Team>,
    instance_id: AgentInstanceId,
}

impl AgentMailbox {
    /// Definitions to advertise only on sessions with a bound mailbox.
    pub fn tool_definitions() -> [agentor_model::ToolDefinition; 7] {
        agentor_tools::builtin::team::definitions()
    }

    /// Dispatches a coordination tool as this member, or returns `None` for other tools.
    pub fn invoke_tool(
        &self,
        call: &agentor_model::ToolCall,
    ) -> Result<Option<serde_json::Value>, CoordinationToolError> {
        agentor_tools::builtin::team::invoke(&self.team, &self.instance_id, call)
    }

    /// The coordinator endpoint of a team.
    pub fn coordinator(team: Arc<Team>) -> Self {
        Self {
            instance_id: team.coordinator().clone(),
            team,
        }
    }

    /// A member endpoint. The identity is supplied by the host that opened the
    /// session, never by a model argument.
    pub fn new(team: Arc<Team>, instance_id: AgentInstanceId) -> Self {
        Self { team, instance_id }
    }
    pub(crate) fn recipients(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "coordinator": self.team.coordinator().0,
            "available": self.team.members().ok()?.into_iter().take(32).map(|m| m.instance_id.0).collect::<Vec<_>>()
        }))
    }

    pub fn instance_id(&self) -> &AgentInstanceId {
        &self.instance_id
    }

    pub fn send(&self, to: AgentInstanceId, body: String) -> Result<(), TeamError> {
        self.team.send_direct(DirectMessage {
            from: self.instance_id.clone(),
            to,
            body,
        })
    }

    pub fn receive(&self) -> Result<Option<DirectMessage>, TeamError> {
        self.team.receive_direct(&self.instance_id)
    }

    pub fn peek(&self) -> Result<Option<DirectMessage>, TeamError> {
        self.team.peek_direct(&self.instance_id)
    }

    pub(crate) fn unread(&self) -> Result<usize, TeamError> {
        self.team.unread(&self.instance_id)
    }

    pub(crate) fn subscribe(&self) -> tokio::sync::watch::Receiver<()> {
        self.team.subscribe()
    }

    pub(crate) fn settle_mail(&self, session: &agentor_core::Session) -> Result<(), TeamError> {
        let receipts = session
            .tool_results()
            .filter(|(name, _)| *name == "team_receive")
            .filter_map(|(_, raw)| {
                serde_json::from_str::<serde_json::Value>(raw).ok()?["delivery"].as_u64()
            });
        self.team.settle_mail(&self.instance_id, receipts)
    }

    pub fn members(&self) -> Result<Vec<Member>, TeamError> {
        self.team.members()
    }

    pub fn work_items(&self) -> Result<Vec<WorkItem>, TeamError> {
        self.team.work_items()
    }

    pub fn claim(&self, item: &WorkItemId) -> Result<(), TeamError> {
        self.team.claim_work_item(&self.instance_id, item)
    }

    pub fn finish(
        &self,
        item: &WorkItemId,
        outcome: WorkOutcome,
        artifacts: Vec<String>,
    ) -> Result<(), TeamError> {
        self.team
            .finish_work_item(&self.instance_id, item, outcome, artifacts)
    }
}
