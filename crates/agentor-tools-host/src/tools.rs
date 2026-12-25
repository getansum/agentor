mod catalog;
mod commands;
mod delegation;
mod file_access;
mod history;
pub mod mailbox;
mod mcp_host;
mod mcp_results;
mod memory;
pub mod session_actions;
mod session_inspect;
mod session_models;
mod session_settings;
mod skills;
mod wait;
mod yielding;
use mcp_results::McpResults;
pub use yielding::WakeTrigger;

/// Terminal tests share the process-wide PTY slot pool; keep them serial so a
/// capacity test cannot starve a concurrent terminal round trip.
#[cfg(test)]
static TERMINAL_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod skill_tests;
#[cfg(test)]
mod tests;

use std::{error::Error, io, path::PathBuf, sync::Arc};

use agentor_core::{
    DeletionPolicy, GoalSnapshot, PermissionAction, PermissionDecision, PermissionMode,
    PermissionPolicy, Session, WorkspaceTrust,
};
use agentor_model::ToolCall;
use agentor_session_store::ExternalActionKind;
use agentor_tasks::{TaskHandle, TaskRegistry};
use agentor_tools::Workspace;
use agentor_tools::builtin::rust_source::WorkspaceSymbols;
use agentor_tools::builtin::{self, Access, FileMutation, Outcome, State, Tool, git, mcp, symbols};
use agentor_workspace_change::file_history::FileHistory;
use agentor_workspace_change::git_summary::{
    GitSummaryError, checked_repository_with_cancellation,
};
use serde_json::{Value, json};

use crate::host::{DelegationError, HostDelegation, HostGoalTool, HostMcpConfig};
use crate::memory::LocalMemory;
use agentor_executor::permissions::PermissionRequests;
pub use agentor_executor::supervisor::Supervisor;

pub type ProcessTask = TaskHandle<Value, Value>;
pub type ProcessRegistry = Arc<TaskRegistry<Value, Value>>;

/// Errors of the host boundary that the model-facing dispatch surfaces as text.
#[derive(Debug, thiserror::Error)]
pub enum ToolHostError {
    #[error("the workspace is not trusted")]
    UntrustedWorkspace,
    #[error("skill activation failed: {0}")]
    Skill(String),
    #[error("persistence failed: {0}")]
    Persistence(String),
    #[error("MCP is unavailable in this session")]
    McpUnavailable,
    #[error("{0}")]
    Mcp(String),
    #[error("{0}")]
    Catalog(#[from] SetPermissionModeError),
    #[error("{0}")]
    Delegation(#[from] DelegationError),
}

impl From<agentor_mcp::McpError> for ToolHostError {
    fn from(error: agentor_mcp::McpError) -> Self {
        Self::Mcp(error.to_string())
    }
}

impl From<String> for ToolHostError {
    fn from(error: String) -> Self {
        Self::Mcp(error)
    }
}

/// Delegation as the dispatcher holds it: the host service that owns the
/// workers and the team board.
pub struct Delegation {
    pub host: Arc<dyn HostDelegation>,
}

pub use agentor_tools::builtin::{Editing, ParseAnswerError, WebSearch, parse_answer};
pub use catalog::SetPermissionModeError;
pub use catalog::configure_catalog;
use catalog::{Extensions, install_catalog, session_definitions};
pub use catalog::{definitions, definitions_for, hosted_definitions};
pub use history::{HistoryDispatchError, HistoryRecording};
pub use mailbox::AgentMailbox;

/// A model-facing tool result or a question that needs a host response.
pub enum ToolOutput {
    Data(Value),
    Question(builtin::QuestionRequest),
}

fn followup_tools(name: &str, data: &Value) -> Vec<&'static str> {
    let process_log = data["diagnostics"]["attempt_id"].is_u64();
    let agent = data["id"].as_str().is_some_and(|id| !id.is_empty());
    let work = &data["work"];
    let submitted =
        work["review"] == "submitted" && work["partial"] == false && data["stale"] != true;
    let related: &[&str] = match name {
        "exec" | "shell" if data["id"].is_u64() && data["pty"] == true => {
            &["process_input", "process_output", "process_wait"]
        }
        "exec" | "shell" if data["id"].is_u64() => &["process_output", "process_wait"],
        "process_output" if data["status"] == "running" => &["process_stop", "process_wait"],
        "agent_start" if agent && data["status"] == "started" => &["agent_status", "agent_wait"],
        "agent_status" | "agent_wait" if agent => {
            match (
                submitted && work["published"] == true,
                submitted && work["ready"] == true,
                data["operations"]
                    .as_array()
                    .is_some_and(|ops| !ops.is_empty()),
            ) {
                (true, _, _) => &["agent_diff", "agent_accept"],
                (_, true, _) => &["agent_diff", "agent_publish"],
                (_, _, true) => &["agent_diff", "agent_cancel", "agent_wait"],
                _ => &[],
            }
        }
        "agent_publish" if submitted && work["published"] == true => {
            &["agent_diff", "agent_accept"]
        }
        "tool_search" | "mcp_call" | "mcp_read_resource" if data["mcp_result"].is_string() => {
            &["mcp_result"]
        }
        _ => &[],
    };
    let mut selected = related.to_vec();
    if process_log && matches!(name, "exec" | "shell" | "process_output" | "process_wait") {
        selected.push(agentor_executor::command::PROCESS_LOG);
    }
    if agent
        && matches!(name, "agent_status" | "agent_wait")
        && data["reply_diagnostics"]["attempt_id"].is_u64()
    {
        selected.push(agentor_executor::command::AGENT_REPLY);
    }
    selected
}

enum Dispatched {
    Output(ToolOutput),
    Mutation(FileMutation),
    Batch(Vec<FileMutation>, Value),
}

impl Dispatched {
    fn into_output(self) -> ToolOutput {
        match self {
            Self::Output(output) => output,
            Self::Mutation(change) => ToolOutput::Data(change.into_output()),
            Self::Batch(_, status) => ToolOutput::Data(status),
        }
    }
}

/// Read-only project access with deletion denied and no trust decision.
pub fn read_only_policy() -> PermissionPolicy {
    PermissionPolicy::new(
        PermissionMode::ReadOnly,
        DeletionPolicy::Deny,
        WorkspaceTrust::Undecided,
    )
}

/// Per-turn dispatcher. Snapshot IDs are valid only in this instance.
pub struct Dispatcher {
    observation: wait::Observation,
    yielding: yielding::YieldState,
    pub supervisor: Supervisor,
    local_only: bool,
    coding_project: Option<std::path::PathBuf>,
    workspace: Workspace,
    symbols: WorkspaceSymbols,
    policy: PermissionPolicy,
    editing: Editing,
    builtins: State,
    skills: skills::Skills,
    mailbox: Option<AgentMailbox>,
    memory: Option<LocalMemory>,
    mcp: Option<agentor_mcp::McpClient>,
    mcp_config: Option<Arc<dyn HostMcpConfig>>,
    mcp_results: McpResults,
    pub delegated_images: Vec<agentor_model::ImageRef>,
    pub mcp_progress: tokio::sync::watch::Sender<String>,
    pub sampling: Option<(std::sync::Arc<dyn agentor_model::ModelProvider>, String)>,
    pending_mcp: Option<PendingMcp>,
    lsp: Option<agentor_index::LanguageServer>,
    delegation: Option<Delegation>,
    goal_tool: Option<Arc<dyn HostGoalTool>>,
    origin: agentor_protocol::SessionOrigin,
    /// The one-time model choice of this session instance, shared with the
    /// handle through which the client decides.
    next_model: Arc<crate::next_model::NextModel>,
    /// The project's settings and the proposal to change one, shared likewise.
    settings: Arc<crate::settings::Settings>,
    embeddings: Option<(
        agentor_model::HttpEmbeddings,
        Option<agentor_storage::EmbeddingCache>,
    )>,
    history_enabled: bool,
    permissions: Option<PermissionRequests>,
    cancellation: agentor_model::CancellationToken,
    processes: commands::Processes,
    external_actions: Option<agentor_session_store::ExternalActions>,
    selected_tools: Option<Vec<String>>,
}

impl std::fmt::Debug for Dispatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dispatcher")
            .field("local_only", &self.local_only)
            .field("policy", &self.policy)
            .field("delegation", &self.delegation.is_some())
            .finish()
    }
}

fn access_mode(mode: PermissionMode) -> agentor_protocol::AccessMode {
    use agentor_protocol::AccessMode;
    match mode {
        PermissionMode::ReadOnly => AccessMode::ReadOnly,
        PermissionMode::ReadWrite => AccessMode::ReadWrite,
        PermissionMode::Bypass => AccessMode::Bypass,
    }
}

impl Dispatcher {
    pub fn process_registry(&self) -> ProcessRegistry {
        self.processes.tasks.clone()
    }

    pub fn unread(&self) -> Result<usize, agentor_agents::TeamError> {
        self.mailbox.as_ref().map_or(Ok(0), AgentMailbox::unread)
    }

    pub fn team_snapshot(
        &self,
        session: &Session,
    ) -> Result<(agentor_core::TeamWorkCounts, String), String> {
        let Some(mailbox) = &self.mailbox else {
            return Ok(Default::default());
        };
        let current = session.goal().map(|goal| agentor_agents::WorkGoal {
            id: goal.id().0,
            revision: goal.revision().0,
        });
        self.read_team_snapshot(current, || mailbox.work_items().map_err(|e| e.to_string()))
    }

    fn read_team_snapshot(
        &self,
        current: Option<agentor_agents::WorkGoal>,
        read: impl FnOnce() -> Result<Vec<agentor_agents::WorkItem>, String>,
    ) -> Result<(agentor_core::TeamWorkCounts, String), String> {
        use agentor_agents::WorkStatus;
        if self.local_only {
            return Ok(Default::default());
        }
        let mut counts = agentor_core::TeamWorkCounts::default();
        let mut items = Vec::new();
        for item in read()? {
            if item.goal.map(|g| g.id) != current.map(|g| g.id) {
                continue;
            }
            // Older assignments still block completion. Observe all revisions for progress.
            if item.goal == current || matches!(item.status, WorkStatus::Assigned(_)) {
                match item.status {
                    WorkStatus::Open => counts.open += 1,
                    WorkStatus::Assigned(_) => counts.assigned += 1,
                    WorkStatus::Failed(_) => counts.failed += 1,
                    WorkStatus::Submitted(_) => counts.submitted += 1,
                    WorkStatus::Completed(_) => (),
                }
            }
            if current.is_some() {
                items.push((item.spec.id.0, item.status));
            }
        }
        let Some(goal) = current else {
            return Ok((counts, String::new()));
        };
        let attempts = self.saved_attempts()?.unwrap_or_default();
        let workers = attempts
            .iter()
            .filter(|attempt| {
                attempt.unresolved
                    && attempt.kind == ExternalActionKind::AgentTurn
                    && attempt.goal.is_some_and(|(id, _)| id.0 == goal.id)
            })
            .map(|attempt| (attempt.worker.as_deref(), format!("{:?}", attempt.status)))
            .collect::<std::collections::BTreeSet<_>>();
        Ok((counts, json!([items, workers]).to_string()))
    }

    pub fn settle_mail(&self, session: &Session) -> Result<(), ToolHostError> {
        if let Some(mailbox) = &self.mailbox {
            mailbox
                .settle_mail(session)
                .map_err(|error| ToolHostError::Persistence(error.to_string()))?;
        }
        Ok(())
    }

    pub fn check_completion_dependencies(
        &self,
        session: &Session,
        goal: &GoalSnapshot,
    ) -> Result<(), String> {
        use agentor_tasks::TaskStatus;
        if self.unread().map_err(|e| e.to_string())? > 0 {
            return Err(
                "review unread team findings with team_receive(batch:true) before verification"
                    .into(),
            );
        }
        if self.processes.tasks.list().iter().any(|task| {
            matches!(
                task.snapshot().status,
                TaskStatus::Queued | TaskStatus::Running | TaskStatus::Cancelling
            )
        }) {
            return Err("background processes are still running; wait for their results".into());
        }
        // Board goal IDs belong to the coordinator, never the worker's local session.
        if !self.local_only
            && let Some(mailbox) = &self.mailbox
        {
            if let Some(attempts) = self.saved_attempts()? {
                delegation::require_reports(session, goal, &attempts)?;
            }
            let items = mailbox.work_items().map_err(|error| error.to_string())?;
            if let Some(item) = items.iter().find(|item| {
                item.goal.is_some_and(|reference| {
                    reference.id == goal.id.0
                        && (reference.revision == goal.revision.0
                            || matches!(item.status, agentor_agents::WorkStatus::Assigned(_)))
                }) && !matches!(item.status, agentor_agents::WorkStatus::Completed(_))
            }) {
                return Err(format!(
                    "work item {} is not accepted; resolve or rework it",
                    item.spec.id.0
                ));
            }
        }
        Ok(())
    }

    pub fn on_process(&mut self, register: impl Fn(ProcessTask, String) + Send + Sync + 'static) {
        self.processes.registered = Some(Box::new(register));
    }

    pub fn set_external_actions(&mut self, scope: Option<agentor_session_store::ExternalActions>) {
        self.processes.set_external_actions(scope.clone());
        self.external_actions = scope;
    }

    pub fn external_actions(&self) -> Option<&agentor_session_store::ExternalActions> {
        self.external_actions.as_ref()
    }

    /// The goal revision the current operation runs under.
    fn action_goal(&self) -> Option<crate::host::GoalReference> {
        self.external_actions.as_ref()?.goal_reference()
    }

    /// The attempts the owner conversation saved, read through the delegation
    /// host that owns them. `None` without a host or a saved conversation.
    fn saved_attempts(&self) -> Result<Option<Vec<crate::host::SavedAttempt>>, String> {
        match &self.delegation {
            Some(delegation) => delegation
                .host
                .saved_attempts()
                .map_err(|error| error.to_string()),
            None => Ok(None),
        }
    }

    pub fn update_action_goal(&mut self, goal: &GoalSnapshot) {
        if let Some(mut scope) = self.external_actions.clone() {
            scope.set_goal(goal.id, goal.revision);
            self.set_external_actions(Some(scope));
        }
    }
    pub fn new(workspace: &Workspace, policy: PermissionPolicy) -> Self {
        let symbols = WorkspaceSymbols::open(workspace);
        Self::with_symbols(workspace, policy, symbols)
    }
    pub fn media_store(&self) -> crate::media::MediaStore {
        crate::media::MediaStore::new(
            self.coding_project
                .as_deref()
                .unwrap_or(self.workspace.root()),
        )
    }

    fn with_symbols(
        workspace: &Workspace,
        policy: PermissionPolicy,
        symbols: WorkspaceSymbols,
    ) -> Self {
        Self {
            local_only: false,
            observation: Default::default(),
            yielding: Default::default(),
            supervisor: Default::default(),
            coding_project: None,
            workspace: workspace.clone(),
            symbols,
            policy,
            editing: Editing::default(),
            builtins: State::default(),
            skills: skills::Skills::default(),
            mailbox: None,
            memory: None,
            mcp: None,
            mcp_config: None,
            mcp_results: McpResults::new(workspace.root()),
            delegated_images: vec![],
            mcp_progress: tokio::sync::watch::channel(String::new()).0,
            sampling: None,
            pending_mcp: None,
            lsp: None,
            delegation: None,
            goal_tool: None,
            origin: agentor_protocol::SessionOrigin::default(),
            next_model: Arc::default(),
            settings: Arc::default(),
            embeddings: None,
            history_enabled: false,
            permissions: None,
            cancellation: agentor_model::CancellationToken::new(),
            processes: commands::Processes::default(),
            external_actions: None,
            selected_tools: None,
        }
    }

    pub fn with_editing(mut self, editing: Editing) -> Self {
        self.editing = editing;
        self
    }

    pub fn with_web_search(mut self, settings: WebSearch) -> Self {
        self.builtins.set_web_search(settings);
        self
    }

    /// States the facts this dispatcher cannot derive from its own policy: the
    /// client, the profile and the model that serves the session. Set before
    /// the catalog is installed, since `session_inspect` depends on the client.
    pub fn with_origin(mut self, origin: agentor_protocol::SessionOrigin) -> Self {
        self.set_origin(origin);
        self
    }

    pub fn origin(&self) -> &agentor_protocol::SessionOrigin {
        &self.origin
    }

    /// Serves another model of the same session: its edit format and origin.
    /// The caller installs the catalog afterwards.
    pub fn set_model(&mut self, editing: Editing, origin: agentor_protocol::SessionOrigin) {
        self.editing = editing;
        self.set_origin(origin);
    }

    pub fn editing(&self) -> Editing {
        self.editing
    }

    /// The conditions a message sent with `mode` would run under; `None`
    /// keeps the present mode.
    pub fn conditions(&self, mode: Option<PermissionMode>) -> crate::next_model::Conditions {
        let mut projection = self.session_projection();
        if let Some(mode) = mode {
            projection.access_mode = access_mode(mode);
        }
        crate::next_model::Conditions::of(&projection)
    }

    /// The model proposals of this session instance. The client decides them
    /// through this handle; the model only proposes and reads.
    pub fn next_model(&self) -> &Arc<crate::next_model::NextModel> {
        &self.next_model
    }

    /// The settings of the project and the proposal to change one.
    pub fn settings(&self) -> &Arc<crate::settings::Settings> {
        &self.settings
    }

    /// Continues the proposals of `previous`, the dispatcher this one replaces
    /// inside the same session instance, so the client's handle keeps
    /// addressing them.
    pub fn adopt_proposals(&mut self, previous: &Self) {
        self.next_model = previous.next_model.clone();
        self.settings = previous.settings.clone();
        self.settings.set_origin(&self.origin);
    }

    /// Replaces the origin when the session is reconfigured in place: the
    /// next request, and the tool calls of its response, run under it.
    pub fn set_origin(&mut self, origin: agentor_protocol::SessionOrigin) {
        self.settings.set_origin(&origin);
        self.origin = origin;
    }

    /// The conditions of the requests this dispatcher serves tools for. Access
    /// mode and trust are read from the live policy, so a manual change is
    /// visible to the next call.
    pub fn session_projection(&self) -> agentor_protocol::SessionProjection {
        use agentor_protocol::{SessionProjection, SessionRole, SessionScope};
        SessionProjection {
            version: SessionProjection::VERSION,
            client: self.origin.client,
            scope: SessionScope::Project,
            role: if self.local_only {
                SessionRole::Worker
            } else {
                SessionRole::Primary
            },
            profile: self.origin.profile.clone(),
            model: self.origin.model.clone(),
            workspace_trusted: self.policy.workspace_trust() == WorkspaceTrust::Trusted,
            access_mode: access_mode(self.policy.mode()),
            next_model: self.next_model.accepted(),
        }
    }

    /// Places this dispatcher's catalog on the session. Every caller that
    /// builds a dispatcher for a session must do this instead of installing a
    /// bare catalog, otherwise host tools such as `session_goal` are missing.
    pub fn install_catalog(&self, session: &mut Session) -> Result<(), SetPermissionModeError> {
        install_catalog(
            session,
            self.policy,
            self.editing.format,
            self.extensions(),
            self.goal_tool.as_deref(),
        )
    }

    pub fn set_skill_home(&mut self, home: Option<std::path::PathBuf>) {
        self.skills = skills::Skills::with_home(home);
    }

    pub fn set_skill_directory(&mut self, directory: Option<std::path::PathBuf>) {
        self.skills.set_directory(directory);
    }

    pub fn refresh_skills(&mut self, session: &mut Session) {
        self.skills.refresh(&self.workspace, session);
    }

    pub fn user_skills(&self) -> Value {
        self.skills.user_catalog(&self.workspace)
    }

    pub fn prepare_skill(
        &self,
        id: &str,
        arguments: &str,
    ) -> Result<(String, String), ToolHostError> {
        self.skills
            .prepare_activation(&self.workspace, id, arguments)
            .map_err(|error| ToolHostError::Skill(error.to_string()))
    }

    pub fn activate_skill(&mut self, activation: (String, String)) {
        self.skills.activate(activation);
    }

    pub fn skill_activation(&self) -> Option<(String, String)> {
        self.skills.activation().cloned()
    }

    pub fn local_only(mut self) -> Self {
        self.local_only = true;
        if self.coding_project.is_none() {
            self.policy = self.policy.with_mode(PermissionMode::ReadOnly);
        }
        self
    }

    pub fn for_coding_worker(mut self, project: &std::path::Path) -> Self {
        self.coding_project = Some(project.to_owned());
        self
    }

    pub fn is_local_only(&self) -> bool {
        self.local_only
    }

    /// Only a runtime-bound, non-coding team worker can verify a source report.
    pub fn report_workspace(&self) -> Option<&Workspace> {
        (self.local_only
            && self.mailbox.is_some()
            && self.coding_project.is_none()
            && self.policy.mode() == PermissionMode::ReadOnly)
            .then_some(&self.workspace)
    }

    pub fn attach_mailbox(
        &mut self,
        session: &mut Session,
        mailbox: AgentMailbox,
    ) -> Result<(), SetPermissionModeError> {
        install_catalog(
            session,
            self.policy,
            self.editing.format,
            Extensions {
                mailbox: true,
                ..self.extensions()
            },
            self.goal_tool.as_deref(),
        )?;
        // Isolated workers read shared Markdown from the dispatching project.
        // A limited copy need not contain those files. Never attach private SQLite.
        // Named workers and interactive coordinators already have scoped recall.
        if self.local_only && self.memory.is_none() {
            let project = self
                .coding_project
                .as_deref()
                .unwrap_or(self.workspace.root());
            crate::project_memory::attach(session, project.to_owned(), None);
        }
        self.mailbox = Some(mailbox);
        Ok(())
    }

    pub fn set_permission_mode(
        &mut self,
        session: &mut Session,
        mode: PermissionMode,
    ) -> Result<(), SetPermissionModeError> {
        if self.local_only && mode != self.policy.mode() {
            return Err(SetPermissionModeError::LocalOnly);
        }
        let updated = self.policy.with_mode(mode);
        install_catalog(
            session,
            updated,
            self.editing.format,
            self.extensions(),
            self.goal_tool.as_deref(),
        )?;
        agentor_diagnostics::info!(event = "permission_mode_changed", previous = ?self.policy.mode(), current = ?mode);
        let lowered = mode == PermissionMode::ReadOnly
            || self.policy.mode() == PermissionMode::Bypass && mode == PermissionMode::ReadWrite;
        self.policy = updated;
        if lowered {
            self.processes.stop_all();
        }
        if mode == PermissionMode::ReadOnly {
            if let Some(mcp) = &mut self.mcp {
                mcp.disconnect();
            }
            if let Some(lsp) = &mut self.lsp {
                lsp.disconnect();
            }
        }
        Ok(())
    }

    /// Records the trust decision and lets the host attach the instructions
    /// that only a trusted workspace may load. `attach` runs after the catalog
    /// is updated and before the decision is published; its failure keeps the
    /// previous catalog.
    pub fn trust_session(
        &mut self,
        session: &mut Session,
        attach: impl FnOnce(&mut Session) -> Result<(), ToolHostError>,
        save: impl FnOnce() -> Result<(), ToolHostError>,
    ) -> Result<(), ToolHostError> {
        if self.local_only {
            return Err(SetPermissionModeError::LocalOnly.into());
        }
        match self.policy.workspace_trust() {
            WorkspaceTrust::Trusted => return save(),
            WorkspaceTrust::Untrusted => return Err(ToolHostError::UntrustedWorkspace),
            WorkspaceTrust::Undecided => {}
        }
        let updated = self.policy.with_workspace_trust(WorkspaceTrust::Trusted);
        let pending = self
            .pending_mcp
            .as_ref()
            .map(|source| source.load(self.workspace.root()))
            .transpose()?
            .flatten();
        let mut extensions = self.extensions();
        extensions.mcp |= pending.is_some();
        install_catalog(
            session,
            updated,
            self.editing.format,
            extensions,
            self.goal_tool.as_deref(),
        )?;
        if let Err(error) = save() {
            install_catalog(
                session,
                self.policy,
                self.editing.format,
                self.extensions(),
                self.goal_tool.as_deref(),
            )?;
            return Err(error);
        }
        if let Some(client) = pending {
            self.mcp = Some(client);
        }
        self.pending_mcp = None;
        if let Err(error) = attach(session) {
            install_catalog(
                session,
                self.policy,
                self.editing.format,
                self.extensions(),
                self.goal_tool.as_deref(),
            )?;
            return Err(error);
        }
        self.policy = updated;
        agentor_diagnostics::info!(event = "session_workspace_trusted");
        Ok(())
    }

    fn capture_memory(&self) -> Option<&crate::memory::LocalMemory> {
        self.memory.as_ref().filter(|_| {
            !self.local_only && self.policy.workspace_trust() != WorkspaceTrust::Untrusted
        })
    }

    pub fn resume_memory(
        &self,
        outbox: Option<agentor_session_store::CaptureOutbox>,
        cancellation: &agentor_model::CancellationToken,
    ) {
        let Some(memory) = self.capture_memory() else {
            return;
        };
        if let Some(outbox) = outbox {
            let memory = memory.clone();
            outbox.deliver(memory.capture_scope(), cancellation, move |intent| {
                memory.enqueue_intent(intent)
            });
        }
        memory.resume_capture(cancellation);
    }

    pub fn prepare_memory(
        &self,
        history: &[agentor_model::Message],
        cancellation: &agentor_model::CancellationToken,
    ) -> Option<crate::memory::CaptureIntent> {
        let memory = self.capture_memory()?;
        let reference = self
            .external_actions()
            .and_then(|actions| actions.turn_reference())
            .or_else(|| {
                let mut bytes = [0; 32];
                getrandom::fill(&mut bytes).ok()?;
                Some(blake3::Hash::from_bytes(bytes).to_hex().to_string())
            })?;
        memory.prepare_capture(history, &reference, cancellation)
    }

    pub fn enqueue_unsaved_memory(
        &self,
        intent: agentor_session_store::CaptureIntent,
        cancellation: &agentor_model::CancellationToken,
    ) {
        if !cancellation.is_cancelled()
            && let Some(memory) = self.capture_memory()
        {
            memory.enqueue_intent(intent);
        }
    }

    pub fn attach_memory(
        &mut self,
        session: &mut Session,
        memory: LocalMemory,
    ) -> Result<(), SetPermissionModeError> {
        install_catalog(
            session,
            self.policy,
            self.editing.format,
            Extensions {
                memory: true,
                ..self.extensions()
            },
            self.goal_tool.as_deref(),
        )?;
        self.memory = Some(memory);
        Ok(())
    }

    pub fn configure_default_mcp(
        &mut self,
        session: &mut Session,
        home: Option<&std::path::Path>,
    ) -> Result<(), ToolHostError> {
        let Some(config) = self.mcp_config.clone() else {
            return Ok(());
        };
        let source = PendingMcp {
            home: home.map(ToOwned::to_owned),
            config,
        };
        match self.policy.workspace_trust() {
            WorkspaceTrust::Trusted => {
                self.mcp = source.load(self.workspace.root())?;
                install_catalog(
                    session,
                    self.policy,
                    self.editing.format,
                    self.extensions(),
                    self.goal_tool.as_deref(),
                )?;
            }
            WorkspaceTrust::Undecided => self.pending_mcp = Some(source),
            WorkspaceTrust::Untrusted => {}
        }
        Ok(())
    }

    /// Supplies MCP discovery. Without it no MCP server is ever configured.
    pub fn with_mcp_config(mut self, config: Arc<dyn HostMcpConfig>) -> Self {
        self.mcp_config = Some(config);
        self
    }

    /// Supplies the host-owned goal tool (`session_goal`).
    pub fn with_goal_tool(mut self, tool: Arc<dyn HostGoalTool>) -> Self {
        self.goal_tool = Some(tool);
        self
    }

    pub fn attach_mcp(
        &mut self,
        session: &mut Session,
        config: agentor_mcp::McpConfig,
    ) -> Result<(), SetPermissionModeError> {
        install_catalog(
            session,
            self.policy,
            self.editing.format,
            Extensions {
                mcp: true,
                ..self.extensions()
            },
            self.goal_tool.as_deref(),
        )?;
        self.mcp = Some(agentor_mcp::McpClient::new(self.workspace.root(), config));
        Ok(())
    }

    pub fn attach_lsp(
        &mut self,
        session: &mut Session,
        lsp: agentor_index::LanguageServer,
    ) -> Result<(), SetPermissionModeError> {
        install_catalog(
            session,
            self.policy,
            self.editing.format,
            Extensions {
                lsp: true,
                ..self.extensions()
            },
            self.goal_tool.as_deref(),
        )?;
        self.lsp = Some(lsp);
        Ok(())
    }

    pub fn delegation(&self) -> Option<&Delegation> {
        self.delegation.as_ref()
    }

    pub fn attach_delegation(
        &mut self,
        session: &mut Session,
        mailbox: Option<AgentMailbox>,
        host: Arc<dyn HostDelegation>,
    ) -> Result<(), SetPermissionModeError> {
        install_catalog(
            session,
            self.policy,
            self.editing.format,
            Extensions {
                mailbox: true,
                delegation: true,
                automatic_delegation: host.is_automatic(),
                worker_profiles: host.profiles(),
                project_services: host.project_services(),
                ..self.extensions()
            },
            self.goal_tool.as_deref(),
        )?;
        self.mailbox = mailbox;
        self.delegation = Some(Delegation { host });
        Ok(())
    }

    pub fn attach_embeddings(
        &mut self,
        session: &mut Session,
        embeddings: agentor_model::HttpEmbeddings,
        cache: Option<agentor_storage::EmbeddingCache>,
    ) -> Result<(), SetPermissionModeError> {
        install_catalog(
            session,
            self.policy,
            self.editing.format,
            Extensions {
                embeddings: true,
                ..self.extensions()
            },
            self.goal_tool.as_deref(),
        )?;
        self.embeddings = Some((embeddings, cache));
        Ok(())
    }

    pub fn enable_history(&mut self, session: &mut Session) -> Result<(), SetPermissionModeError> {
        install_catalog(
            session,
            self.policy,
            self.editing.format,
            Extensions {
                history: true,
                ..self.extensions()
            },
            self.goal_tool.as_deref(),
        )?;
        self.history_enabled = true;
        Ok(())
    }

    pub fn history_tool(
        &self,
        history: &mut agentor_workspace_change::file_history::FileHistory,
        call: &ToolCall,
    ) -> Result<Option<ToolOutput>, HistoryDispatchError> {
        if !builtin::history::Request::handles(&call.name) {
            return Ok(None);
        }
        let request =
            builtin::history::Request::parse(&call.name, Value::Object(call.arguments.clone()))
                .map_err(|error| HistoryDispatchError::BeforePublication(Box::new(error)))?;
        history::invoke(history, &self.workspace, self.policy, request)
            .map(|value| Some(ToolOutput::Data(value)))
            .map_err(HistoryDispatchError::BeforePublication)
    }

    /// Dispatch once, preserving the distinction between a dispatch failure and a
    /// history failure after confirmed publication. Do not retry the latter write.
    pub async fn dispatch_with_history(
        &mut self,
        history: Option<&mut FileHistory>,
        call: &ToolCall,
        observe: impl FnMut(&mut [builtin::FileMutation]),
    ) -> Result<ToolOutput, HistoryDispatchError> {
        let Some(history) = history else {
            return self.invoke_observed(call, None, observe).await;
        };
        if let Some(result) = self.history_tool(history, call)? {
            return Ok(result);
        }
        let change_set = history
            .next_change_set_id()
            .map_err(HistoryDispatchError::BeforePublication)?;
        self.invoke_observed(call, Some(history.recording(&change_set)), observe)
            .await
    }

    fn extensions(&self) -> Extensions {
        Extensions {
            local_only: self.local_only,
            coding_worker: self.coding_project.is_some(),
            mailbox: self.mailbox.is_some() || self.delegation.is_some(),
            memory: self.memory.is_some(),
            mcp: self.mcp.is_some(),
            lsp: self.lsp.is_some(),
            delegation: self.delegation.is_some(),
            project_services: self
                .delegation
                .as_ref()
                .is_some_and(|delegation| delegation.host.project_services()),
            automatic_delegation: self
                .delegation
                .as_ref()
                .is_some_and(|delegation| delegation.host.is_automatic()),
            worker_profiles: self
                .delegation
                .as_ref()
                .map(|delegation| delegation.host.profiles())
                .unwrap_or_default(),
            embeddings: self.embeddings.is_some(),
            history: self.history_enabled,
            yield_enabled: self.yielding.enabled,
            inspect: session_inspect::available(self.local_only, &self.origin),
            model_choice: session_models::available(self.local_only, &self.origin),
            settings: session_settings::available(self.local_only, &self.origin, &self.settings),
        }
    }

    pub fn policy(&self) -> PermissionPolicy {
        self.policy
    }

    /// The catalog this dispatcher currently advertises: the same definitions
    /// `install_catalog` places on a session, for callers that build a session
    /// before the dispatcher is attached.
    pub fn catalog(&self) -> serde_json::Result<Vec<agentor_model::ToolDefinition>> {
        session_definitions(
            self.policy,
            self.editing.format,
            &self.extensions(),
            self.goal_tool.as_deref(),
        )
    }

    pub fn can_prepare_edits(&self) -> bool {
        allows(self.policy, PermissionAction::WriteProject)
    }

    pub fn read_only_fork(&self) -> Self {
        let mut fork =
            Self::with_symbols(&self.workspace, read_only_policy(), self.symbols.clone());
        fork.local_only = self.local_only;
        fork
    }

    pub fn invoke_inspection(&mut self, call: &ToolCall) -> Result<Value, Box<dyn Error>> {
        let args = Value::Object(call.arguments.clone());
        match Tool::from_name(&call.name) {
            Some(tool) => self.builtins.inspect(
                &self.workspace.for_file_tools().with_path_wildcards(),
                tool,
                args,
                self.editing.format,
            ),
            None => inspect_symbols(&self.symbols, &call.name, args),
        }
    }

    pub fn reset_turn(&mut self) {
        self.skills.reset();
        self.take_yield();
        self.set_yield_allowed(false);
    }

    pub fn attach_permissions(&mut self, permissions: PermissionRequests) {
        self.permissions = Some(permissions);
    }

    pub fn scope_permissions(
        &mut self,
        instance: agentor_protocol::SessionInstanceId,
        command: agentor_protocol::CommandId,
    ) {
        self.permissions = self
            .permissions
            .as_ref()
            .map(|permissions| permissions.for_turn(instance, command));
    }

    pub fn set_cancellation(&mut self, token: &agentor_model::CancellationToken) {
        self.cancellation = token.clone();
    }

    pub fn take_selected_tools(&mut self) -> Option<Vec<String>> {
        self.selected_tools.take()
    }

    pub fn artifacts(&self) -> impl Iterator<Item = (&str, &str)> {
        self.builtins.artifacts()
    }

    /// Dispatches one call without history recording. The session executor
    /// records history and goal evidence; this entry point serves fixtures
    /// and the runtime's own integration tests.
    pub async fn invoke(&mut self, call: &ToolCall) -> Result<ToolOutput, Box<dyn Error>> {
        self.dispatch(call).await.map(Dispatched::into_output)
    }

    /// Opts one call into file history. The caller supplies a change-set ID unique across
    /// workspaces and must associate the history workspace ID with this working tree.
    /// File publication, blob storage, and journal append are separate operations. A journal
    /// failure does not undo publication or make it safe to repeat the file operation.
    pub async fn invoke_with_history(
        &mut self,
        call: &ToolCall,
        recording: HistoryRecording<'_>,
    ) -> Result<ToolOutput, HistoryDispatchError> {
        self.invoke_observed(call, Some(recording), |_| {}).await
    }

    pub async fn invoke_observed(
        &mut self,
        call: &ToolCall,
        recording: Option<HistoryRecording<'_>>,
        mut observe: impl FnMut(&mut [FileMutation]),
    ) -> Result<ToolOutput, HistoryDispatchError> {
        let mut result = self
            .dispatch(call)
            .await
            .map_err(HistoryDispatchError::BeforePublication)?;
        match &mut result {
            Dispatched::Mutation(change) => {
                let changes = std::slice::from_mut(change);
                observe(changes);
                if let Some(recording) = recording {
                    history::record(recording, changes)?;
                }
            }
            Dispatched::Batch(changes, status) => {
                observe(changes);
                if let Some(recording) = recording
                    && let Err(error) = history::record(recording, changes)
                {
                    status["history_error"] = json!(error.to_string());
                    status["retry_safe"] = json!(false);
                }
            }
            Dispatched::Output(ToolOutput::Data(data)) => {
                // The session intersects these suggestions with its allowed deferred catalog.
                let followups = followup_tools(&call.name, data);
                if !followups.is_empty() {
                    self.selected_tools
                        .get_or_insert_default()
                        .extend(followups.iter().map(|name| (*name).to_owned()));
                }
            }
            Dispatched::Output(ToolOutput::Question(_)) => (),
        }
        Ok(result.into_output())
    }

    async fn dispatch(&mut self, call: &ToolCall) -> Result<Dispatched, Box<dyn Error>> {
        self.dispatch_inner(call).await
    }

    async fn dispatch_inner(&mut self, call: &ToolCall) -> Result<Dispatched, Box<dyn Error>> {
        if self.mailbox.is_none()
            && (call.name == "agent_start" || call.name.starts_with("team_"))
            && let Some(delegation) = self.delegation.as_ref()
            && delegation.host.is_automatic()
            && let Some(team) = delegation.host.automatic_mailbox()
        {
            self.mailbox = Some(team);
        }
        if call.name == "view_image" || crate::media::image_read(call) {
            authorize(self.policy, PermissionAction::ReadProject)?;
            let workspace = self
                .file_workspace(call, Tool::from_name(&call.name))
                .await?;
            let args = Value::Object(call.arguments.clone());
            let media = self.media_store();
            let data = tokio::task::spawn_blocking(move || media.view(&workspace, args)).await??;
            return Ok(Dispatched::Output(ToolOutput::Data(data)));
        }
        if let Some(tool) = Tool::from_name(&call.name) {
            return Box::pin(self.dispatch_builtin(tool, call)).await;
        }
        if call.name == "semantic_search" {
            authorize(self.policy, PermissionAction::ReadProject)?;
            let (provider, cache) = self.embeddings.as_mut().ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "no embeddings endpoint configured")
            })?;
            let data = Box::pin(builtin::semantic_search(
                provider,
                cache.as_mut(),
                self.workspace.clone(),
                Value::Object(call.arguments.clone()),
            ))
            .await?;
            return Ok(Dispatched::Output(ToolOutput::Data(data)));
        }
        if self.delegation.is_none()
            && self.mailbox.is_some()
            && !self.local_only
            && call.name == "agent_status"
        {
            let builtin::delegation::Request::Status(id) = builtin::delegation::Request::parse(
                &call.name,
                Value::Object(call.arguments.clone()),
            )?
            else {
                unreachable!()
            };
            let data = delegation::result_output(&id, None, None, self.action_goal())?;
            return Ok(Dispatched::Output(ToolOutput::Data(data)));
        }
        if let Some(delegation) = &self.delegation
            && builtin::delegation::handles(&call.name)
        {
            let mut request = builtin::delegation::Request::parse(
                &call.name,
                Value::Object(call.arguments.clone()),
            )?;
            if let builtin::delegation::Request::Start(args) = &mut request
                && args.include_images
            {
                args.images = std::mem::take(&mut self.delegated_images);
            }
            let mut data = Box::pin(delegation::invoke(
                delegation::Invocation {
                    host: delegation.host.as_ref(),
                    workspace: &self.workspace,
                    cancellation: &self.cancellation,
                    policy: self.policy,
                    permissions: self.permissions.as_ref(),
                    call: &call.id,
                    goal: self.action_goal(),
                },
                request,
            ))
            .await?;
            if call.name == "agent_status"
                && let Some(id) = data["id"].as_str()
                && let Some(progress) = delegation.host.worker_progress(id)
            {
                data["operations"] = progress;
            }
            return Ok(Dispatched::Output(ToolOutput::Data(data)));
        }
        if matches!(
            call.name.as_str(),
            "definitions" | "references" | "diagnostics" | "rename_symbol" | "apply_rename_symbol"
        ) {
            authorize(self.policy, PermissionAction::ActivateExecutableSettings)?;
            let server = self.lsp.as_mut().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "no language server configured for this session",
                )
            })?;
            if call.name == "apply_rename_symbol" {
                authorize(self.policy, PermissionAction::WriteProject)?;
                let outcome = Box::pin(self.builtins.apply_rename(
                    server,
                    &self.workspace,
                    call.arguments.clone(),
                ))
                .await?;
                return Ok(self.accept_outcome(outcome));
            }
            let data = Box::pin(builtin::language_server(
                server,
                &self.workspace,
                &call.name,
                Value::Object(call.arguments.clone()),
            ))
            .await?;
            return Ok(Dispatched::Output(ToolOutput::Data(data)));
        }
        if call.name == session_inspect::NAME {
            if !session_inspect::available(self.local_only, &self.origin) {
                return Err(
                    "session_inspect is available only to the primary agent of an interactive session"
                        .into(),
                );
            }
            let data = session_inspect::read(
                &self.session_projection(),
                Value::Object(call.arguments.clone()),
            )?;
            return Ok(Dispatched::Output(ToolOutput::Data(data)));
        }
        if session_models::handles(&call.name) {
            if !session_models::available(self.local_only, &self.origin) {
                return Err(agentor_protocol::ProposalError::Unavailable.into());
            }
            let data = session_models::invoke(
                &call.name,
                &call.id,
                Value::Object(call.arguments.clone()),
                &self.session_projection(),
                &self.origin,
                &self.next_model,
            )?;
            return Ok(Dispatched::Output(ToolOutput::Data(data)));
        }
        if session_settings::handles(&call.name) {
            if !session_settings::available(self.local_only, &self.origin, &self.settings) {
                return Err(agentor_protocol::SettingError::Unavailable.into());
            }
            let data = session_settings::invoke(
                &call.name,
                &call.id,
                Value::Object(call.arguments.clone()),
                &self.session_projection(),
                &self.origin,
                &self.settings,
            )?;
            return Ok(Dispatched::Output(ToolOutput::Data(data)));
        }
        if call.name == session_actions::NAME {
            if !session_actions::available(self.policy, self.local_only) {
                return Err("session actions require a trusted coordinator".into());
            }
            let scope = self
                .external_actions
                .as_ref()
                .ok_or("this session records no actions")?;
            let data = session_actions::read(scope, Value::Object(call.arguments.clone()))?;
            return Ok(Dispatched::Output(ToolOutput::Data(data)));
        }
        if matches!(
            call.name.as_str(),
            agentor_executor::command::PROCESS_LOG | agentor_executor::command::AGENT_REPLY
        ) {
            if !allows(self.policy, PermissionAction::ReadProject) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "retained output is unavailable in this permission mode",
                )
                .into());
            }
            let scope = self.external_actions.as_ref().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "retained output requires a recorded session",
                )
            })?;
            let scope = scope.clone();
            let args = agentor_executor::command::output_args(
                &call.name,
                Value::Object(call.arguments.clone()),
            )?;
            let live = self.processes.diagnostic_reader();
            let data = tokio::task::spawn_blocking(move || {
                agentor_executor::command::read_diagnostic(&scope, args, live)
                    .map_err(|error| error.to_string())
            })
            .await?
            .map_err(io::Error::other)?;
            return Ok(Dispatched::Output(ToolOutput::Data(data)));
        }
        if call.name == "session_yield" {
            let data = self.session_yield(call)?;
            return Ok(Dispatched::Output(ToolOutput::Data(data)));
        }
        if builtin::commands::Process::handles(&call.name) {
            if !commands::available(self.policy) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "process tools are unavailable in read-only mode",
                )
                .into());
            }
            let request = builtin::commands::Process::parse(
                &call.name,
                Value::Object(call.arguments.clone()),
            )?;
            let data = tokio::select! {
                _ = self.cancellation.cancelled() => return Err(io::Error::new(io::ErrorKind::Interrupted, "process observation cancelled").into()),
                result = self.processes.query(request) => result?,
            };
            return Ok(Dispatched::Output(ToolOutput::Data(data)));
        }
        if let Some(client) = &mut self.mcp
            && mcp::handles(&call.name)
        {
            if self.local_only || !mcp_available(self.policy) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "MCP requires a trusted workspace and a writable session",
                )
                .into());
            }
            if call.name == "mcp_result" {
                return Ok(Dispatched::Output(ToolOutput::Data(
                    self.mcp_results.read(&call.arguments)?,
                )));
            }
            let needs_approval = self.policy.mode() == PermissionMode::ReadWrite;
            client.set_interactive(self.permissions.is_some());
            let permissions = self.permissions.as_ref();
            let cancellation = &self.cancellation;
            let mut requests = self.permissions.as_ref().and_then(|_| {
                call.arguments
                    .get("server")?
                    .as_str()
                    .map(|id| client.requests(id))
            });
            let mut operation: futures_util::future::BoxFuture<'_, Result<Value, Box<dyn Error>>> =
                Box::pin(mcp::invoke(
                    client,
                    &call.name,
                    Value::Object(call.arguments.clone()),
                    move |server, tool, arguments| {
                        let preview = needs_approval.then(|| serde_json::to_string(arguments));
                        async move {
                            if let Some(preview) = preview {
                                let permissions = permissions.ok_or_else(|| {
                                    io::Error::new(
                                        io::ErrorKind::PermissionDenied,
                                        "this host cannot approve MCP calls",
                                    )
                                })?;
                                permissions
                                    .confirm_mcp_tool(server, tool, preview?, cancellation)
                                    .await?;
                            }
                            Ok(())
                        }
                    },
                ));
            let serve: std::pin::Pin<Box<dyn Future<Output = ()> + Send + '_>> = Box::pin(async {
                if let (Some(queue), Some(rx)) = (permissions, requests.as_mut()) {
                    while let Some(request) = rx.recv().await {
                        mcp_host::answer(
                            request,
                            &self.mcp_progress,
                            queue,
                            self.sampling.as_ref(),
                            cancellation,
                        )
                        .await;
                    }
                }
                std::future::pending::<()>().await
            });
            let data = tokio::select! {
                    biased;
                    _=cancellation.cancelled()=>return Err(io::Error::new(io::ErrorKind::Interrupted,"MCP cancelled; a tool call may have taken effect").into()),
                    result=&mut operation=>match result {
                        Err(error) => match error.downcast::<agentor_mcp::McpError>() {
                            Ok(error) => return Ok(Dispatched::Output(ToolOutput::Data(error.diagnostic(&call.name)))),
                            Err(other) => return Err(other),
                        },
                        Ok(value) => value,
                    },
                    _=serve=>return Err(io::Error::other("MCP host stopped").into()),
            };
            let data = self.mcp_results.retain(data)?;
            return Ok(Dispatched::Output(ToolOutput::Data(data)));
        }
        if let Some(memory) = &self.memory
            && builtin::memory::Request::handles(&call.name)
        {
            let request =
                builtin::memory::Request::parse(&call.name, Value::Object(call.arguments.clone()))?;
            let data = memory::invoke(memory, request, self.workspace.root())?;
            return Ok(Dispatched::Output(ToolOutput::Data(data)));
        }
        if let Some(permissions) = &self.permissions
            && matches!(call.name.as_str(), "exec" | "shell")
        {
            if self.coding_project.is_some()
                && ["background", "pty"]
                    .iter()
                    .any(|key| call.arguments.get(*key).and_then(Value::as_bool) == Some(true))
            {
                return Err(io::Error::other(
                    "implementation workers must run checks in the foreground",
                )
                .into());
            }
            self.processes.supervisor = self.supervisor.clone();
            let data = Box::pin(self.processes.invoke(
                call,
                self.workspace.root(),
                self.policy,
                permissions,
                self.cancellation.clone(),
            ))
            .await?;
            return Ok(Dispatched::Output(ToolOutput::Data(data)));
        }
        if self.coding_project.is_some() && catalog::research_submission(&call.name) {
            return Err(io::Error::other(catalog::IMPLEMENTATION_HINT).into());
        }
        if let Some(mailbox) = &self.mailbox
            && let Some(mut data) = match mailbox.invoke_tool(call) {
                Ok(data) => data,
                Err(error) => {
                    let Some(mut data) = error.diagnostic() else {
                        return Err(error.into());
                    };
                    if call.name == "team_send"
                        && let Some(recipients) = mailbox.recipients()
                    {
                        data["coordinator"] = recipients["coordinator"].clone();
                        data["available"] = recipients["available"].clone();
                    }
                    return Ok(Dispatched::Output(ToolOutput::Data(data)));
                }
            }
        {
            if call.name == "team_board"
                && !self.local_only
                && let Some(scope) = self.external_actions()
                && let Some((goal, _)) = scope.goal_reference()
            {
                // Commands and workflows are recorded by this host; worker turns
                // and publications by the delegation host.
                let unresolved = scope.unresolved_for_goal(goal)?;
                let attempts = self.saved_attempts()?.unwrap_or_default();
                let phases: std::collections::BTreeMap<_, _> = self
                    .delegation
                    .as_ref()
                    .map(|d| d.host.worker_phases())
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
                if let Some(items) = data["items"].as_array_mut() {
                    for item in items {
                        let Some(worker) = item["assignee"].as_str() else {
                            continue;
                        };
                        let phase = phases.get(worker);
                        let attempt = attempts.iter().rev().find(|attempt| {
                            attempt.kind == ExternalActionKind::AgentTurn
                                && attempt.worker.as_deref() == Some(worker)
                        });
                        let state = match (phase, attempt.map(|a| a.status)) {
                            (Some(agentor_protocol::SessionPhase::Running), _) => "running",
                            (
                                Some(
                                    agentor_protocol::SessionPhase::WaitingForAnswer(_)
                                    | agentor_protocol::SessionPhase::AnswerRecorded(_),
                                ),
                                _,
                            ) => "needs_input",
                            (
                                _,
                                Some(
                                    agentor_session_store::ExternalActionStatus::Failed
                                    | agentor_session_store::ExternalActionStatus::Cancelled,
                                ),
                            ) => "failed",
                            (_, Some(agentor_session_store::ExternalActionStatus::NeedsInput)) => {
                                "saved_question"
                            }
                            (_, Some(agentor_session_store::ExternalActionStatus::Completed)) => {
                                "finished"
                            }
                            _ if item["status"] == "assigned" => "connection_unconfirmed",
                            _ => continue,
                        };
                        item["worker_state"] = json!({"state":state,"attempt":attempt.map(|a| &a.record["id"]),
                        "next_action":match state {
                            "running" => "use agent_wait",
                            "needs_input" | "saved_question" => "inspect and answer the saved question",
                            "finished" => "collect and review the worker result",
                            _ => "reconcile the session actions and checkout before team_rework",
                        }});
                    }
                }
                data["unresolved"] = json!(
                    unresolved
                        .iter()
                        .map(|a| json!({"attempt":a, "next_action":a.reconciliation_hint()}))
                        .chain(
                            attempts
                                .iter()
                                .filter(|attempt| {
                                    attempt.unresolved
                                        && attempt.goal.is_some_and(|(id, _)| id == goal)
                                })
                                .map(|attempt| json!({"attempt":attempt.record, "next_action":attempt.reconciliation_hint})),
                        )
                        .collect::<Vec<_>>()
                );
            }
            return Ok(Dispatched::Output(ToolOutput::Data(data)));
        }
        let args = Value::Object(call.arguments.clone());
        let result = match call.name.as_str() {
            "symbols" | "project_map" => {
                authorize(self.policy, PermissionAction::ReadProject)?;
                inspect_symbols(&self.symbols, &call.name, args)?
            }
            name if git::handles(name) => {
                authorize(self.policy, PermissionAction::ActivateExecutableSettings)?;
                let root = self.workspace.root().to_path_buf();
                git::invoke(
                    move |cancellation| {
                        let trust = WorkspaceTrust::Trusted;
                        checked_repository_with_cancellation(
                            &root,
                            trust,
                            GitSummaryError::TrustRequired { trust },
                            cancellation,
                        )
                    },
                    name,
                    args,
                    &self.cancellation,
                )
                .await?
            }
            _ => {
                agentor_diagnostics::warn!(event = "unknown_tool");
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown tool").into());
            }
        };
        Ok(Dispatched::Output(ToolOutput::Data(result)))
    }

    async fn dispatch_builtin(
        &mut self,
        tool: Tool,
        call: &ToolCall,
    ) -> Result<Dispatched, Box<dyn Error>> {
        if !builtin_available(tool, self.local_only) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "external web tools are unavailable in local-only sessions",
            )
            .into());
        }
        let confirm_delete = tool.access() == Access::Delete
            && matches!(
                self.policy.evaluate(PermissionAction::DeleteProject),
                PermissionDecision::RequireConfirmation(_)
            );
        match tool.access() {
            Access::Read => authorize(self.policy, PermissionAction::ReadProject)?,
            Access::Write => authorize(self.policy, PermissionAction::WriteProject)?,
            Access::Delete if !confirm_delete => {
                authorize(self.policy, PermissionAction::DeleteProject)?;
            }
            Access::Delete | Access::Question => (),
        }
        if tool == Tool::WebDownload && call.arguments.get("path").is_some_and(Value::is_string) {
            authorize(self.policy, PermissionAction::WriteProject)?;
        }
        let workspace = self.file_workspace(call, Some(tool)).await?;
        if confirm_delete {
            let permissions = self.permissions.as_ref().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "this host cannot approve file deletion",
                )
            })?;
            let path = self.builtins.deletion_target(&workspace, &call.arguments)?;
            permissions
                .confirm_file_deletion(
                    self.workspace.root().to_path_buf(),
                    path,
                    &self.cancellation,
                )
                .await?;
        }
        if matches!(tool, Tool::SkillsList | Tool::SkillRead)
            && let Some(result) = self
                .skills
                .invoke(tool.name(), Value::Object(call.arguments.clone()))
        {
            return Ok(Dispatched::Output(ToolOutput::Data(result?)));
        }
        let policy = self.policy;
        let editing = self.editing;
        let extensions = self.extensions();
        let outcome = self
            .builtins
            .invoke(
                &workspace,
                tool,
                Value::Object(call.arguments.clone()),
                editing,
                allows(policy, PermissionAction::WriteProject),
                || {
                    session_definitions(
                        policy,
                        editing.format,
                        &extensions,
                        self.goal_tool.as_deref(),
                    )
                },
            )
            .await?;
        let mut outcome = outcome;
        if let Outcome::SelectedTools { data, .. } = &mut outcome {
            extensions.explain_unavailable(policy, data);
        }
        if let Outcome::SelectedTools { data, names } = &mut outcome
            && let Some(query) = call.arguments.get("query").and_then(Value::as_str)
            && mcp_available(policy)
            && !self.local_only
            && let Some(client) = self.mcp.as_mut()
        {
            client.set_interactive(self.permissions.is_some());
            tokio::select! {
                _=self.cancellation.cancelled()=>return Err(io::Error::new(io::ErrorKind::Interrupted,"MCP search cancelled").into()),
                _=Box::pin(mcp_host::search(client,query,data,names))=>{}
            }
            *data = self.mcp_results.retain(data.take())?;
        }
        Ok(self.accept_outcome(outcome))
    }

    fn accept_outcome(&mut self, outcome: Outcome) -> Dispatched {
        match outcome {
            Outcome::Data(data) => Dispatched::Output(ToolOutput::Data(data)),
            Outcome::Question(question) => Dispatched::Output(ToolOutput::Question(question)),
            Outcome::Mutation(change) => Dispatched::Mutation(change),
            Outcome::Batch(changes, status) => Dispatched::Batch(changes, status),
            Outcome::SelectedTools { data, names } => {
                self.selected_tools = Some(names);
                Dispatched::Output(ToolOutput::Data(data))
            }
        }
    }
}

/// Effect on goal evidence, independent of tool permissions.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ResultEffect {
    Preserves,
    MayChange,
    CheckCommand,
}

/// Preserve evidence only for known observations. Extension tools default to
/// MayChange, including future tools and opaque external operations.
pub fn result_effect(call: &ToolCall) -> ResultEffect {
    use ResultEffect::{CheckCommand, MayChange, Preserves};

    if let Some(tool) = Tool::from_name(&call.name) {
        return if tool.preserves_goal_evidence() {
            Preserves
        } else {
            MayChange
        };
    }
    match call.name.as_str() {
        "exec" | "shell"
            if !["background", "pty"]
                .iter()
                .any(|key| call.arguments.get(*key) == Some(&Value::Bool(true))) =>
        {
            CheckCommand
        }
        name if git::handles(name) => Preserves,
        "file_history" | "symbols" | "project_map" | "semantic_search" | "memory_search"
        | "agent_status" | "agent_wait" | "agent_diff" | "agent_accept" | "team_board"
        | "team_members" | "process_status" | "process_output" | "process_wait" | "mcp_servers"
        | "session_yield" => Preserves,
        _ => MayChange,
    }
}

fn builtin_available(tool: Tool, local_only: bool) -> bool {
    !local_only || !tool.uses_external_web()
}

fn allows(policy: PermissionPolicy, action: PermissionAction) -> bool {
    policy.evaluate(action) == PermissionDecision::Allow
}

struct PendingMcp {
    home: Option<PathBuf>,
    config: Arc<dyn HostMcpConfig>,
}

impl PendingMcp {
    fn load(&self, root: &std::path::Path) -> Result<Option<agentor_mcp::McpClient>, String> {
        self.config.discover(self.home.as_deref(), root)
    }
}

pub fn mcp_available(policy: PermissionPolicy) -> bool {
    policy.mode() != PermissionMode::ReadOnly
        && allows(policy, PermissionAction::ActivateExecutableSettings)
}

fn authorize(policy: PermissionPolicy, action: PermissionAction) -> io::Result<()> {
    match policy.evaluate(action) {
        PermissionDecision::Allow => Ok(()),
        decision => {
            agentor_diagnostics::warn!(event = "permission_denied", ?action, ?decision, mode = ?policy.mode());
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("permission denied for {action:?}: {decision:?}"),
            ))
        }
    }
}

fn inspect_symbols(
    index: &WorkspaceSymbols,
    name: &str,
    args: Value,
) -> Result<Value, Box<dyn Error>> {
    match name {
        "symbols" => symbols::find(index, args),
        "project_map" => symbols::project_map(index, args),
        _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown tool").into()),
    }
}
