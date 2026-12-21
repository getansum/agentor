mod catalog;
mod commands;
mod delegation;
mod file_access;
mod history;
mod mcp_host;
mod mcp_results;
mod memory;
pub(crate) mod session_actions;
mod skills;
mod wait;
mod yielding;
use mcp_results::McpResults;
pub(crate) use yielding::WakeTrigger;

#[cfg(test)]
mod skill_tests;
#[cfg(test)]
mod tests;

use std::{error::Error, io};

use agentor_core::{
    DeletionPolicy, PermissionAction, PermissionDecision, PermissionMode, PermissionPolicy,
    Session, WorkspaceTrust,
};
use agentor_model::ToolCall;
use agentor_tools::Workspace;
use agentor_tools::builtin::rust_source::WorkspaceSymbols;
use agentor_tools::builtin::{self, Access, FileMutation, Outcome, State, Tool, git, mcp, symbols};
use serde_json::{Value, json};

use crate::agents::AgentMailbox;
use crate::git_summary::{GitSummaryError, checked_repository_with_cancellation};
use crate::permissions::PermissionRequests;

pub use agentor_tools::builtin::{Editing, ParseAnswerError, parse_answer};
pub use catalog::SetPermissionModeError;
pub(crate) use catalog::configure_catalog;
use catalog::{Extensions, install_catalog, session_definitions};
#[cfg(any(test, feature = "test-support"))]
pub use catalog::{definitions, definitions_for};
pub use history::{HistoryDispatchError, HistoryRecording};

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
        selected.push(crate::process::PROCESS_LOG);
    }
    if agent
        && matches!(name, "agent_status" | "agent_wait")
        && data["reply_diagnostics"]["attempt_id"].is_u64()
    {
        selected.push(crate::process::AGENT_REPLY);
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
    pub(crate) supervisor: crate::supervisor::Supervisor,
    local_only: bool,
    coding_project: Option<std::path::PathBuf>,
    workspace: Workspace,
    symbols: WorkspaceSymbols,
    policy: PermissionPolicy,
    editing: Editing,
    builtins: State,
    skills: skills::Skills,
    mailbox: Option<AgentMailbox>,
    memory: Option<crate::memory::LocalMemory>,
    mcp: Option<agentor_mcp::McpClient>,
    mcp_results: McpResults,
    pub(crate) delegated_images: Vec<agentor_model::ImageRef>,
    pub(crate) mcp_progress: tokio::sync::watch::Sender<String>,
    pub(crate) sampling: Option<(std::sync::Arc<dyn agentor_model::ModelProvider>, String)>,
    pending_mcp: Option<PendingMcp>,
    lsp: Option<agentor_index::LanguageServer>,
    delegation: Option<crate::coordination::ModelDelegation>,
    embeddings: Option<(
        agentor_model::HttpEmbeddings,
        Option<agentor_storage::EmbeddingCache>,
    )>,
    history_enabled: bool,
    permissions: Option<PermissionRequests>,
    cancellation: agentor_model::CancellationToken,
    processes: commands::Processes,
    external_actions: Option<crate::journal::ExternalActions>,
    selected_tools: Option<Vec<String>>,
}

impl Dispatcher {
    pub(crate) fn process_registry(&self) -> crate::tasks::ProcessRegistry {
        self.processes.tasks.clone()
    }

    pub(crate) fn unread(&self) -> Result<usize, agentor_agents::TeamError> {
        self.mailbox.as_ref().map_or(Ok(0), AgentMailbox::unread)
    }

    pub(crate) fn team_snapshot(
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
        let unresolved = self
            .external_actions
            .as_ref()
            .map(|scope| scope.unresolved_for_goal(agentor_core::GoalId(goal.id)))
            .transpose()
            .map_err(|e| e.to_string())?
            .unwrap_or_default();
        let workers = unresolved
            .iter()
            .filter(|action| action.kind == crate::journal::ExternalActionKind::AgentTurn)
            .map(|action| (action.executor.as_deref(), format!("{:?}", action.status)))
            .collect::<std::collections::BTreeSet<_>>();
        Ok((counts, json!([items, workers]).to_string()))
    }

    pub(crate) fn settle_mail(&self, session: &Session) -> Result<(), crate::RuntimeError> {
        if let Some(mailbox) = &self.mailbox {
            mailbox
                .settle_mail(session)
                .map_err(|error| crate::RuntimeError::Persistence(error.to_string()))?;
        }
        Ok(())
    }

    pub(crate) fn check_completion_dependencies(
        &self,
        session: &Session,
        goal: &crate::goal::GoalSnapshot,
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
            if let Some(scope) = self.external_actions() {
                delegation::require_reports(session, goal, scope)?;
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

    pub(crate) fn on_process(
        &mut self,
        register: impl Fn(crate::tasks::ProcessTask, String) + Send + Sync + 'static,
    ) {
        self.processes.registered = Some(Box::new(register));
    }

    pub(crate) fn set_external_actions(&mut self, scope: Option<crate::journal::ExternalActions>) {
        self.processes.set_external_actions(scope.clone());
        self.external_actions = scope;
    }

    pub(crate) fn external_actions(&self) -> Option<&crate::journal::ExternalActions> {
        self.external_actions.as_ref()
    }

    pub(crate) fn update_action_goal(&mut self, goal: &crate::goal::GoalSnapshot) {
        if let Some(mut scope) = self.external_actions.clone() {
            scope.set_goal(goal.id, goal.revision);
            self.set_external_actions(Some(scope));
        }
    }
    pub fn new(workspace: &Workspace, policy: PermissionPolicy) -> Self {
        let symbols = WorkspaceSymbols::open(workspace);
        Self::with_symbols(workspace, policy, symbols)
    }
    pub(crate) fn media_store(&self) -> crate::media::MediaStore {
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
            mcp_results: McpResults::new(workspace.root()),
            delegated_images: vec![],
            mcp_progress: tokio::sync::watch::channel(String::new()).0,
            sampling: None,
            pending_mcp: None,
            lsp: None,
            delegation: None,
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

    pub(crate) fn set_skill_home(&mut self, home: Option<std::path::PathBuf>) {
        self.skills = skills::Skills::with_home(home);
    }

    pub(crate) fn set_skill_directory(&mut self, directory: Option<std::path::PathBuf>) {
        self.skills.set_directory(directory);
    }

    pub(crate) fn refresh_skills(&mut self, session: &mut Session) {
        self.skills.refresh(&self.workspace, session);
    }

    pub(crate) fn user_skills(&self) -> Value {
        self.skills.user_catalog(&self.workspace)
    }

    pub(crate) fn prepare_skill(
        &self,
        id: &str,
        arguments: &str,
    ) -> Result<(String, String), crate::RuntimeError> {
        self.skills
            .prepare_activation(&self.workspace, id, arguments)
            .map_err(|error| crate::RuntimeError::Skill(error.to_string()))
    }

    pub(crate) fn activate_skill(&mut self, activation: (String, String)) {
        self.skills.activate(activation);
    }

    pub(crate) fn skill_activation(&self) -> Option<(String, String)> {
        self.skills.activation().cloned()
    }

    pub(crate) fn local_only(mut self) -> Self {
        self.local_only = true;
        if self.coding_project.is_none() {
            self.policy = self.policy.with_mode(PermissionMode::ReadOnly);
        }
        self
    }

    pub(crate) fn for_coding_worker(mut self, project: &std::path::Path) -> Self {
        self.coding_project = Some(project.to_owned());
        self
    }

    pub(crate) fn is_local_only(&self) -> bool {
        self.local_only
    }

    /// Only a runtime-bound, non-coding team worker can verify a source report.
    pub(crate) fn report_workspace(&self) -> Option<&Workspace> {
        (self.local_only
            && self.mailbox.is_some()
            && self.coding_project.is_none()
            && self.policy.mode() == PermissionMode::ReadOnly)
            .then_some(&self.workspace)
    }

    pub(crate) fn attach_mailbox(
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

    pub(crate) fn set_permission_mode(
        &mut self,
        session: &mut Session,
        mode: PermissionMode,
    ) -> Result<(), SetPermissionModeError> {
        if self.local_only && mode != self.policy.mode() {
            return Err(SetPermissionModeError::LocalOnly);
        }
        let updated = self.policy.with_mode(mode);
        install_catalog(session, updated, self.editing.format, self.extensions())?;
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

    pub(crate) fn trust_session(
        &mut self,
        session: &mut Session,
        project: &std::sync::Arc<crate::instructions::WorkspaceInstructions>,
        save: impl FnOnce() -> Result<(), crate::RuntimeError>,
    ) -> Result<(), crate::RuntimeError> {
        if self.local_only {
            return Err(SetPermissionModeError::LocalOnly.into());
        }
        match self.policy.workspace_trust() {
            WorkspaceTrust::Trusted => return save(),
            WorkspaceTrust::Untrusted => return Err(crate::RuntimeError::UntrustedWorkspace),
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
        install_catalog(session, updated, self.editing.format, extensions)?;
        if let Err(error) = save() {
            install_catalog(session, self.policy, self.editing.format, self.extensions())?;
            return Err(error);
        }
        if let Some(client) = pending {
            self.mcp = Some(client);
        }
        self.pending_mcp = None;
        if project.enabled() {
            crate::instructions::attach_scoped(session, &self.workspace, project, true);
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

    pub(crate) fn resume_memory(
        &self,
        outbox: Option<crate::journal::CaptureOutbox<'_>>,
        cancellation: &agentor_model::CancellationToken,
    ) {
        let Some(memory) = self.capture_memory() else {
            return;
        };
        if let Some(outbox) = outbox {
            outbox.deliver(memory, cancellation);
        }
        memory.resume_capture(cancellation);
    }

    pub(crate) fn prepare_memory(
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

    pub(crate) fn enqueue_unsaved_memory(
        &self,
        intent: crate::memory::CaptureIntent,
        cancellation: &agentor_model::CancellationToken,
    ) {
        if !cancellation.is_cancelled()
            && let Some(memory) = self.capture_memory()
        {
            memory.enqueue_intent(intent);
        }
    }

    pub(crate) fn attach_memory(
        &mut self,
        session: &mut Session,
        memory: crate::memory::LocalMemory,
    ) -> Result<(), SetPermissionModeError> {
        install_catalog(
            session,
            self.policy,
            self.editing.format,
            Extensions {
                memory: true,
                ..self.extensions()
            },
        )?;
        self.memory = Some(memory);
        Ok(())
    }

    pub(crate) fn configure_default_mcp(
        &mut self,
        session: &mut Session,
        home: Option<&std::path::Path>,
    ) -> Result<(), crate::RuntimeError> {
        let source = PendingMcp {
            home: home.map(ToOwned::to_owned),
        };
        match self.policy.workspace_trust() {
            WorkspaceTrust::Trusted => {
                self.mcp = source.load(self.workspace.root())?;
                install_catalog(session, self.policy, self.editing.format, self.extensions())?;
            }
            WorkspaceTrust::Undecided => self.pending_mcp = Some(source),
            WorkspaceTrust::Untrusted => {}
        }
        Ok(())
    }

    pub(crate) fn attach_mcp(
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
        )?;
        self.mcp = Some(agentor_mcp::McpClient::new(self.workspace.root(), config));
        Ok(())
    }

    pub(crate) fn attach_lsp(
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
        )?;
        self.lsp = Some(lsp);
        Ok(())
    }

    pub(crate) fn delegation(&self) -> Option<&crate::coordination::ModelDelegation> {
        self.delegation.as_ref()
    }

    pub(crate) fn attach_delegation(
        &mut self,
        session: &mut Session,
        mailbox: Option<AgentMailbox>,
        delegation: crate::coordination::ModelDelegation,
    ) -> Result<(), SetPermissionModeError> {
        install_catalog(
            session,
            self.policy,
            self.editing.format,
            Extensions {
                mailbox: true,
                delegation: true,
                automatic_delegation: delegation.is_automatic(),
                worker_profiles: delegation
                    .profiles()
                    .into_iter()
                    .flatten()
                    .map(str::to_owned)
                    .collect(),
                project_journal: delegation.project_journal(),
                ..self.extensions()
            },
        )?;
        self.mailbox = mailbox;
        self.delegation = Some(delegation);
        Ok(())
    }

    pub(crate) fn attach_embeddings(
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
        )?;
        self.embeddings = Some((embeddings, cache));
        Ok(())
    }

    pub(crate) fn enable_history(
        &mut self,
        session: &mut Session,
    ) -> Result<(), SetPermissionModeError> {
        install_catalog(
            session,
            self.policy,
            self.editing.format,
            Extensions {
                history: true,
                ..self.extensions()
            },
        )?;
        self.history_enabled = true;
        Ok(())
    }

    pub(crate) fn history_tool(
        &self,
        history: &mut crate::file_history::FileHistory,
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

    fn extensions(&self) -> Extensions {
        Extensions {
            local_only: self.local_only,
            coding_worker: self.coding_project.is_some(),
            mailbox: self.mailbox.is_some() || self.delegation.is_some(),
            memory: self.memory.is_some(),
            mcp: self.mcp.is_some(),
            lsp: self.lsp.is_some(),
            delegation: self.delegation.is_some(),
            project_journal: self
                .delegation
                .as_ref()
                .is_some_and(crate::coordination::ModelDelegation::project_journal),
            automatic_delegation: self
                .delegation
                .as_ref()
                .is_some_and(crate::coordination::ModelDelegation::is_automatic),
            worker_profiles: self
                .delegation
                .as_ref()
                .and_then(|delegation| delegation.profiles())
                .into_iter()
                .flatten()
                .map(str::to_owned)
                .collect(),
            embeddings: self.embeddings.is_some(),
            history: self.history_enabled,
            yield_enabled: self.yielding.enabled,
        }
    }

    pub(crate) fn policy(&self) -> PermissionPolicy {
        self.policy
    }

    pub(crate) fn expose_reads(&mut self) {
        self.builtins.expose_reads();
    }

    pub(crate) fn can_prepare_edits(&self) -> bool {
        allows(self.policy, PermissionAction::WriteProject)
    }

    pub(crate) fn read_only_fork(&self) -> Self {
        let mut fork =
            Self::with_symbols(&self.workspace, read_only_policy(), self.symbols.clone());
        fork.local_only = self.local_only;
        fork
    }

    pub(crate) fn invoke_inspection(&mut self, call: &ToolCall) -> Result<Value, Box<dyn Error>> {
        let args = Value::Object(call.arguments.clone());
        match Tool::from_name(&call.name) {
            Some(tool) => self.builtins.inspect(
                &self.workspace.for_file_tools(),
                tool,
                args,
                self.editing.format,
            ),
            None => inspect_symbols(&self.symbols, &call.name, args),
        }
    }

    pub(crate) fn reset_turn(&mut self) {
        self.builtins.reset_turn();
        self.skills.reset();
        self.take_yield();
        self.set_yield_allowed(false);
    }

    pub(crate) fn attach_permissions(&mut self, permissions: PermissionRequests) {
        self.permissions = Some(permissions);
    }

    pub(crate) fn scope_permissions(
        &mut self,
        instance: agentor_protocol::SessionInstanceId,
        command: agentor_protocol::CommandId,
    ) {
        self.permissions = self
            .permissions
            .as_ref()
            .map(|permissions| permissions.for_turn(instance, command));
    }

    pub(crate) fn set_cancellation(&mut self, token: &agentor_model::CancellationToken) {
        self.cancellation = token.clone();
    }

    pub(crate) fn take_selected_tools(&mut self) -> Option<Vec<String>> {
        self.selected_tools.take()
    }

    pub(crate) fn artifacts(&self) -> impl Iterator<Item = (&str, &str)> {
        self.builtins.artifacts()
    }

    #[cfg(test)]
    pub async fn invoke(&mut self, call: &ToolCall) -> Result<ToolOutput, Box<dyn Error>> {
        self.dispatch(call).await.map(Dispatched::into_output)
    }

    /// Opts one call into file history. The caller supplies a change-set ID unique across
    /// workspaces and must associate the history workspace ID with this working tree.
    /// File publication, blob storage, and journal append are separate operations. A journal
    /// failure does not undo publication or make it safe to repeat the file operation.
    #[cfg(test)]
    pub async fn invoke_with_history(
        &mut self,
        call: &ToolCall,
        recording: HistoryRecording<'_>,
    ) -> Result<ToolOutput, HistoryDispatchError> {
        self.invoke_observed(call, Some(recording), |_| {}).await
    }

    pub(crate) async fn invoke_observed(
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
                    recording.record(changes)?;
                }
            }
            Dispatched::Batch(changes, status) => {
                observe(changes);
                if let Some(recording) = recording
                    && let Err(error) = recording.record(changes)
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
        if self.mailbox.is_none()
            && (call.name == "agent_start" || call.name.starts_with("team_"))
            && let Some(delegation) = &self.delegation
            && delegation.is_automatic()
        {
            let team = delegation
                .coordination()?
                .team()
                .for_automatic_delegation()?;
            self.mailbox = Some(AgentMailbox::coordinator(team));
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
            let data = delegation::result_output(
                &id,
                None,
                self.external_actions
                    .as_ref()
                    .map(|scope| (scope, call.id.as_str())),
            )?;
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
                delegation,
                &self.workspace,
                &self.cancellation,
                self.policy,
                self.permissions.as_ref(),
                request,
                self.external_actions
                    .as_ref()
                    .map(|scope| (scope, call.id.as_str())),
            ))
            .await?;
            if call.name == "agent_status"
                && let Some(id) = data["id"].as_str()
                && let Some(worker) = delegation
                    .coordination()?
                    .worker_sessions()
                    .into_iter()
                    .find(|s| s.agent_name().as_deref() == Some(id))
            {
                data["operations"] = worker.supervisor().progress();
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
        if call.name == session_actions::NAME {
            if !session_actions::available(self.policy, self.local_only) {
                return Err("session actions require a trusted coordinator".into());
            }
            let scope = self.external_actions.as_ref().ok_or("no session journal")?;
            let data = session_actions::read(scope, Value::Object(call.arguments.clone()))?;
            return Ok(Dispatched::Output(ToolOutput::Data(data)));
        }
        if matches!(
            call.name.as_str(),
            crate::process::PROCESS_LOG
                | crate::process::AGENT_REPLY
                | crate::process::LEGACY_OUTPUT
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
                    "retained output requires a session journal",
                )
            })?;
            let scope = scope.clone();
            let args =
                crate::process::output_args(&call.name, Value::Object(call.arguments.clone()))?;
            let live = self.processes.diagnostic_reader();
            let data = tokio::task::spawn_blocking(move || {
                crate::process::read_diagnostic(&scope, args, live)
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
                let unresolved = scope.unresolved_for_goal(goal)?;
                let phases: std::collections::BTreeMap<_, _> = self
                    .delegation
                    .as_ref()
                    .and_then(|d| d.coordination().ok())
                    .and_then(|owner| owner.list().ok())
                    .into_iter()
                    .flatten()
                    .map(|agent| (agent.member.instance_id.0, agent.phase))
                    .collect();
                let attempts = scope.actions()?;
                if let Some(items) = data["items"].as_array_mut() {
                    for item in items {
                        let Some(worker) = item["assignee"].as_str() else {
                            continue;
                        };
                        let phase = phases.get(worker);
                        let attempt = attempts.iter().rev().find(|action| {
                            action.kind == crate::journal::ExternalActionKind::AgentTurn
                                && action.executor.as_deref() == Some(worker)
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
                                    crate::journal::ExternalActionStatus::Failed
                                    | crate::journal::ExternalActionStatus::Cancelled,
                                ),
                            ) => "failed",
                            (_, Some(crate::journal::ExternalActionStatus::NeedsInput)) => {
                                "saved_question"
                            }
                            (_, Some(crate::journal::ExternalActionStatus::Completed)) => {
                                "finished"
                            }
                            _ if item["status"] == "assigned" => "connection_unconfirmed",
                            _ => continue,
                        };
                        item["worker_state"] = json!({"state":state,"attempt":attempt.map(|a| a.id),
                        "next_action":match state {
                            "running" => "use agent_wait",
                            "needs_input" | "saved_question" => "inspect and answer the saved question",
                            "finished" => "collect and review the worker result",
                            _ => "reconcile the journal and checkout before team_rework",
                        }});
                    }
                }
                data["unresolved"] = json!(
                    unresolved
                        .iter()
                        .map(|a| json!({"attempt":a, "next_action":a.reconciliation_hint()}))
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
                || session_definitions(policy, editing.format, &extensions),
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
pub(crate) enum ResultEffect {
    Preserves,
    MayChange,
    CheckCommand,
}

/// Preserve evidence only for known observations. Extension tools default to
/// MayChange, including future tools and opaque external operations.
pub(crate) fn result_effect(call: &ToolCall) -> ResultEffect {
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
    home: Option<std::path::PathBuf>,
}

impl PendingMcp {
    fn load(
        &self,
        root: &std::path::Path,
    ) -> Result<Option<agentor_mcp::McpClient>, crate::mcp_check::McpCheckError> {
        let config = crate::mcp_check::discover(self.home.as_deref(), root)?.into_config();
        Ok((!config.server_ids().is_empty()).then(|| agentor_mcp::McpClient::new(root, config)))
    }
}

pub(crate) fn mcp_available(policy: PermissionPolicy) -> bool {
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
