//! Pending user decisions shared by clients of a runtime. Only external
//! file operations may offer project-specific, persistent scopes.

mod rules;
pub use rules::ProjectRules;

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use agentor_core::{PermissionDecision, PermissionPolicy};
use agentor_protocol::{
    CommandExecution, CommandId, PermissionOperation, PermissionRequest, PermissionRequestId,
    PermissionResponse, SessionInstanceId,
};
use tokio::sync::{oneshot, watch};

use crate::process::{CancellationToken, Confirmation, ExecOutcome, LocalCommand, ProcessError};

#[derive(Clone)]
pub struct PermissionRequests(Arc<Queue>, Option<(SessionInstanceId, CommandId)>);

/// Observation of pending decisions. Each read returns an owned snapshot so a
/// client can resolve a request while still displaying the snapshot.
pub struct PermissionSubscription(
    watch::Receiver<Vec<PermissionRequest>>,
    Option<SessionInstanceId>,
);

fn belongs_to(request: &PermissionRequest, instance: SessionInstanceId) -> bool {
    request.owner.is_some_and(|(owner, _)| owner == instance)
}

impl PermissionSubscription {
    pub fn snapshot(&self) -> Vec<PermissionRequest> {
        Self::visible(&self.0.borrow(), self.1)
    }

    /// Returns the latest set after a change, or `None` when the queue closes.
    pub async fn changed(&mut self) -> Option<Vec<PermissionRequest>> {
        self.0.changed().await.ok()?;
        Some(Self::visible(&self.0.borrow_and_update(), self.1))
    }

    fn visible(
        requests: &[PermissionRequest],
        instance: Option<SessionInstanceId>,
    ) -> Vec<PermissionRequest> {
        requests
            .iter()
            .filter(|request| instance.is_none_or(|id| belongs_to(request, id)))
            .cloned()
            .collect()
    }
}

struct Queue {
    pending: Mutex<BTreeMap<PermissionRequestId, Pending>>,
    updates: watch::Sender<Vec<PermissionRequest>>,
}

struct Pending {
    request: PermissionRequest,
    answer: oneshot::Sender<PermissionResponse>,
}

impl Default for PermissionRequests {
    fn default() -> Self {
        Self(
            Arc::new(Queue {
                pending: Mutex::new(BTreeMap::new()),
                updates: watch::channel(Vec::new()).0,
            }),
            None,
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PermissionError {
    #[error("permission request is no longer pending")]
    NotPending,
    #[error("permission request ID limit reached")]
    IdLimit,
    #[error("permission queue is unavailable")]
    Unavailable,
    #[error("command cancelled while waiting for permission")]
    Cancelled,
    #[error("permission declined")]
    Declined,
    #[error("invalid project permission scope")]
    InvalidScope,
    #[error("permission storage: {0}")]
    Storage(#[from] rusqlite::Error),
    #[error("permission path: {0}")]
    Path(#[from] std::io::Error),
    #[error(transparent)]
    Process(#[from] ProcessError),
}

impl PermissionRequests {
    pub(crate) fn for_turn(&self, instance: SessionInstanceId, command: CommandId) -> Self {
        Self(self.0.clone(), Some((instance, command)))
    }

    /// Subscribe to the complete pending set; late receivers see current requests.
    pub fn subscribe(&self) -> PermissionSubscription {
        PermissionSubscription(self.0.updates.subscribe(), None)
    }

    /// Observe only requests owned by turns in this session.
    pub fn subscribe_for_session(&self, instance: SessionInstanceId) -> PermissionSubscription {
        PermissionSubscription(self.0.updates.subscribe(), Some(instance))
    }

    /// Resolve a request only if the displayed session owns it.
    pub fn resolve_for_session(
        &self,
        instance: SessionInstanceId,
        id: PermissionRequestId,
        response: PermissionResponse,
    ) -> Result<(), PermissionError> {
        self.take_matching(id, |request| belongs_to(request, instance))?
            .answer
            .send(response)
            .map_err(|_| PermissionError::NotPending)
    }

    pub fn resolve(
        &self,
        id: PermissionRequestId,
        response: PermissionResponse,
    ) -> Result<(), PermissionError> {
        let pending = self.take(id)?;
        pending
            .answer
            .send(response)
            .map_err(|_| PermissionError::NotPending)
    }

    /// Evaluates policy and binds the exact invocation and working directory.
    /// Dropping the prepared operation withdraws an unanswered request.
    pub fn prepare_local_command(
        &self,
        directory: PathBuf,
        policy: PermissionPolicy,
        command: LocalCommand,
    ) -> Result<PreparedLocalCommand, PermissionError> {
        self.prepare_command(directory, policy, command, CommandExecution::Foreground)
    }

    pub(crate) fn prepare_command(
        &self,
        directory: PathBuf,
        policy: PermissionPolicy,
        command: LocalCommand,
        execution: CommandExecution,
    ) -> Result<PreparedLocalCommand, PermissionError> {
        let approval = match LocalCommand::permission(policy) {
            PermissionDecision::Deny(reason) => return Err(ProcessError::Denied(reason).into()),
            PermissionDecision::Allow => None,
            PermissionDecision::RequireConfirmation(_) => {
                Some(self.issue(PermissionOperation::LocalCommand {
                    directory: directory.clone(),
                    program: command.program().to_path_buf(),
                    args: command.args().to_vec(),
                    execution,
                })?)
            }
        };
        Ok(PreparedLocalCommand {
            directory,
            policy,
            command,
            approval,
        })
    }

    pub(crate) async fn confirm_file_deletion(
        &self,
        directory: PathBuf,
        path: PathBuf,
        cancellation: &CancellationToken,
    ) -> Result<(), PermissionError> {
        self.issue(PermissionOperation::DeleteFile { directory, path })?
            .wait(cancellation)
            .await
    }

    pub(crate) async fn confirm_mcp_tool(
        &self,
        server: String,
        tool: String,
        arguments_json: String,
        cancellation: &CancellationToken,
    ) -> Result<(), PermissionError> {
        self.issue(PermissionOperation::McpTool {
            server,
            tool,
            arguments_json,
        })?
        .wait(cancellation)
        .await
    }

    pub(crate) async fn mcp_response(
        &self,
        operation: PermissionOperation,
        cancellation: &CancellationToken,
    ) -> Result<PermissionResponse, PermissionError> {
        self.issue(operation)?.response(cancellation).await
    }

    fn issue(&self, operation: PermissionOperation) -> Result<Approval, PermissionError> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = PermissionRequestId(
            NEXT_ID
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .map_err(|_| PermissionError::IdLimit)?,
        );
        let mut pending = self
            .0
            .pending
            .lock()
            .map_err(|_| PermissionError::Unavailable)?;
        let (answer, receiver) = oneshot::channel();
        pending.insert(
            id,
            Pending {
                request: PermissionRequest {
                    id,
                    operation,
                    owner: self.1,
                },
                answer,
            },
        );
        self.publish(&pending);
        Ok(Approval {
            queue: self.clone(),
            id,
            receiver,
        })
    }

    fn take(&self, id: PermissionRequestId) -> Result<Pending, PermissionError> {
        self.take_matching(id, |_| true)
    }

    fn take_matching(
        &self,
        id: PermissionRequestId,
        matches: impl FnOnce(&PermissionRequest) -> bool,
    ) -> Result<Pending, PermissionError> {
        let mut pending = self
            .0
            .pending
            .lock()
            .map_err(|_| PermissionError::Unavailable)?;
        if !pending.get(&id).is_some_and(|item| matches(&item.request)) {
            return Err(PermissionError::NotPending);
        }
        let request = pending.remove(&id).ok_or(PermissionError::NotPending)?;
        self.publish(&pending);
        Ok(request)
    }

    fn publish(&self, pending: &BTreeMap<PermissionRequestId, Pending>) {
        self.0.updates.send_replace(
            pending
                .values()
                .map(|entry| entry.request.clone())
                .collect(),
        );
    }
}

struct Approval {
    queue: PermissionRequests,
    id: PermissionRequestId,
    receiver: oneshot::Receiver<PermissionResponse>,
}

impl Approval {
    async fn response(
        mut self,
        cancellation: &CancellationToken,
    ) -> Result<PermissionResponse, PermissionError> {
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(PermissionError::Cancelled),
            response = &mut self.receiver => response.map_err(|_| PermissionError::NotPending),
        }
    }
    async fn wait(self, cancellation: &CancellationToken) -> Result<(), PermissionError> {
        match self.response(cancellation).await? {
            PermissionResponse::Approve => Ok(()),
            _ => Err(PermissionError::Declined),
        }
    }
}

impl Drop for Approval {
    fn drop(&mut self) {
        let _ = self.queue.take(self.id);
    }
}

pub struct PreparedLocalCommand {
    directory: PathBuf,
    policy: PermissionPolicy,
    command: LocalCommand,
    approval: Option<Approval>,
}

impl PreparedLocalCommand {
    pub fn request_id(&self) -> Option<PermissionRequestId> {
        self.approval.as_ref().map(|approval| approval.id)
    }

    /// Runs at most once and never starts without an affirmative decision when one is required.
    pub async fn run(
        self,
        cancellation: CancellationToken,
    ) -> Result<ExecOutcome, PermissionError> {
        self.authorize(&cancellation)
            .await?
            .run(cancellation, None)
            .await
    }

    pub(crate) async fn authorize(
        self,
        cancellation: &CancellationToken,
    ) -> Result<AuthorizedLocalCommand, PermissionError> {
        let confirmation = if let Some(approval) = self.approval {
            approval.wait(cancellation).await?;
            Confirmation::Approved
        } else {
            Confirmation::NotProvided
        };
        if cancellation.is_cancelled() {
            return Err(PermissionError::Cancelled);
        }
        Ok(AuthorizedLocalCommand {
            directory: self.directory,
            policy: self.policy,
            command: self.command,
            confirmation,
        })
    }
}

pub(crate) struct AuthorizedLocalCommand {
    directory: PathBuf,
    policy: PermissionPolicy,
    command: LocalCommand,
    confirmation: Confirmation,
}

impl AuthorizedLocalCommand {
    pub(crate) fn output(&self) -> crate::process::watchdog::Output {
        self.command.output.clone()
    }

    pub(crate) async fn open_terminal(
        self,
    ) -> Result<agentor_process::Terminal, Box<dyn std::error::Error>> {
        let args = self
            .command
            .args()
            .iter()
            .map(|arg| {
                arg.to_str().map(str::to_owned).ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "terminal arguments must be UTF-8",
                    )
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(
            agentor_process::Terminal::spawn(self.command.program(), &args, &self.directory)
                .await?,
        )
    }
    pub(crate) async fn run(
        self,
        cancellation: CancellationToken,
        mirrors: Option<(
            &mut agentor_process::OutputMirror<'_>,
            &mut agentor_process::OutputMirror<'_>,
        )>,
    ) -> Result<ExecOutcome, PermissionError> {
        Ok(self
            .command
            .run_with_output(
                &self.directory,
                self.policy,
                self.confirmation,
                cancellation,
                mirrors,
            )
            .await?)
    }
}

#[cfg(test)]
mod tests {
    use agentor_core::{DeletionPolicy, PermissionMode, WorkspaceTrust};

    use super::*;

    fn prepare(queue: &PermissionRequests, program: &str) -> PreparedLocalCommand {
        queue
            .prepare_local_command(
                std::env::temp_dir(),
                PermissionPolicy::new(
                    PermissionMode::ReadWrite,
                    DeletionPolicy::Deny,
                    WorkspaceTrust::Undecided,
                ),
                LocalCommand::direct(program.into(), vec!["literal argument".into()]),
            )
            .unwrap()
    }

    #[tokio::test]
    async fn decisions_are_bound_to_one_invocation_and_consumed_once() {
        let queue = PermissionRequests::default();
        let first_owner = (SessionInstanceId(1), CommandId(1));
        let second_owner = (SessionInstanceId(2), CommandId(1));
        let first = prepare(&queue.for_turn(first_owner.0, first_owner.1), "first");
        let second = prepare(&queue.for_turn(second_owner.0, second_owner.1), "second");
        let updates = queue.subscribe();
        let requests = updates.snapshot();
        let first_id = first.request_id().unwrap();
        let second_id = second.request_id().unwrap();
        assert_eq!(requests[0].id, first_id);
        assert_eq!(requests[1].id, second_id);
        assert_eq!(requests[0].owner, Some(first_owner));
        assert_eq!(requests[1].owner, Some(second_owner));
        assert!(
            matches!(&requests[0].operation, PermissionOperation::LocalCommand { program, args, .. } if program == &PathBuf::from("first") && args == &["literal argument"])
        );

        let mut first_view = queue.subscribe_for_session(first_owner.0);
        let mut second_view = queue.subscribe_for_session(second_owner.0);
        assert_eq!(first_view.snapshot(), vec![requests[0].clone()]);
        assert_eq!(second_view.snapshot(), vec![requests[1].clone()]);
        assert!(matches!(
            queue.resolve_for_session(second_owner.0, first_id, PermissionResponse::Approve),
            Err(PermissionError::NotPending)
        ));
        queue
            .resolve_for_session(first_owner.0, first_id, PermissionResponse::Deny)
            .unwrap();
        assert!(first_view.changed().await.unwrap().is_empty());
        assert_eq!(
            second_view.changed().await.unwrap(),
            vec![requests[1].clone()]
        );
        assert!(matches!(
            queue.resolve(first_id, PermissionResponse::Approve),
            Err(PermissionError::NotPending)
        ));
        assert!(matches!(
            first.run(CancellationToken::new()).await,
            Err(PermissionError::Declined)
        ));
        assert_eq!(updates.snapshot()[0].id, second_id);

        let token = CancellationToken::new();
        token.cancel();
        assert!(matches!(
            second.run(token).await,
            Err(PermissionError::Cancelled)
        ));
        assert!(updates.snapshot().is_empty());
        assert!(matches!(
            queue.resolve(second_id, PermissionResponse::Approve),
            Err(PermissionError::NotPending)
        ));
    }

    #[test]
    fn dropping_pending_operation_withdraws_the_request() {
        let queue = PermissionRequests::default();
        let command = prepare(&queue, "unused");
        let updates = queue.subscribe();
        assert_eq!(updates.snapshot().len(), 1);
        drop(command);
        assert!(updates.snapshot().is_empty());
    }

    #[tokio::test]
    async fn observers_see_new_requests_and_a_different_queue_cannot_approve_them() {
        let queue = PermissionRequests::default();
        let mut updates = queue.subscribe();
        let command = prepare(&queue, "unused");
        let request_id = command.request_id().unwrap();
        assert_eq!(updates.changed().await.unwrap()[0].id, request_id);
        assert!(matches!(
            PermissionRequests::default().resolve(request_id, PermissionResponse::Approve),
            Err(PermissionError::NotPending)
        ));
        drop(command);
        assert!(updates.changed().await.unwrap().is_empty());
    }
}
