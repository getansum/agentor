// Older negotiated protocol versions still use roots and sampling (SEP-2577).
#![allow(deprecated)]
use super::{CallToolResponse, Connection, McpError};
use rmcp::{
    ClientHandler, ErrorData, RoleClient,
    model::*,
    service::{NotificationContext, RequestContext},
};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};

/// Requests live only while the host is driving an authorized operation. Dropping
/// the receiver declines pending requests, including those from idle servers.
pub enum Host {
    Progress(String),
    Sample {
        server: String,
        request: Value,
        reply: oneshot::Sender<Value>,
    },
    Elicit {
        server: String,
        request: Value,
        reply: oneshot::Sender<Value>,
    },
}

pub(super) struct Handler {
    id: String,
    roots: Vec<Root>,
    host: super::HostSlot,
    interactive: bool,
    pub cache: Mutex<Option<Vec<Value>>>,
    pub events: Arc<Mutex<std::collections::BTreeMap<String, Value>>>,
    pub subscription: Mutex<Option<tokio::task::AbortHandle>>,
    pub legacy_uris: Mutex<std::collections::BTreeSet<String>>,
    pub generation: std::sync::atomic::AtomicU64,
}
impl Drop for Handler {
    fn drop(&mut self) {
        if let Some(handle) = self
            .subscription
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.abort()
        }
    }
}

impl Handler {
    pub fn new(id: &str, root: &Path, host: super::HostSlot, interactive: bool) -> Self {
        Self {
            id: id.into(),
            roots: url::Url::from_directory_path(root)
                .ok()
                .map(|u| Root::new(u.to_string()))
                .into_iter()
                .collect(),
            host,
            interactive,
            cache: Default::default(),
            events: Default::default(),
            subscription: Default::default(),
            legacy_uris: Default::default(),
            generation: Default::default(),
        }
    }
    fn sender(&self) -> Option<mpsc::UnboundedSender<Host>> {
        let slot = self.host.lock().ok()?;
        let (id, tx) = slot.as_ref()?;
        (id == &self.id).then(|| tx.clone())
    }
    async fn sample(
        &self,
        params: CreateMessageRequestParams,
    ) -> Result<CreateMessageResult, ErrorData> {
        let denied = || ErrorData::invalid_request("Sampling unavailable or declined", None);
        let (reply, rx) = oneshot::channel();
        self.sender()
            .ok_or_else(denied)?
            .send(Host::Sample {
                server: self.id.clone(),
                request: json!(params),
                reply,
            })
            .map_err(|_| denied())?;
        serde_json::from_value(rx.await.map_err(|_| denied())?).map_err(|_| denied())
    }
    async fn elicit(&self, params: ElicitRequestParams) -> ElicitResult {
        let (reply, rx) = oneshot::channel();
        if let Some(tx) = self.sender()
            && tx
                .send(Host::Elicit {
                    server: self.id.clone(),
                    request: json!(params),
                    reply,
                })
                .is_ok()
            && let Ok(value) = rx.await
            && let Ok(result) = serde_json::from_value(value)
        {
            return result;
        }
        ElicitResult::new(ElicitationAction::Decline)
    }
    /// Preserve task results as well as input rounds; rmcp's high-level tool
    /// helper treats a materialized task as an unexpected response.
    pub async fn call(
        &self,
        c: &Connection,
        mut params: CallToolRequestParams,
    ) -> Result<Value, McpError> {
        loop {
            let result = c.call_tool_once(params.clone()).await?;
            match result {
                CallToolResponse::Complete(result) => return Ok(json!(result)),
                CallToolResponse::Task(task) => return Ok(json!(task)),
                CallToolResponse::InputRequired(round) => {
                    let answers = self
                        .inputs(round.input_requests.unwrap_or_default())
                        .await?;
                    if answers.is_empty() {
                        if round.request_state.is_none() {
                            return Err(McpError::Operation);
                        }
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                    params.input_responses = (!answers.is_empty()).then_some(answers);
                    params.request_state = round.request_state;
                }
                _ => return Err(McpError::Operation),
            }
        }
    }
    pub async fn inputs(&self, requests: InputRequests) -> Result<InputResponses, McpError> {
        let mut answers = InputResponses::new();
        for (key, request) in requests {
            let value = match request {
                InputRequest::ListRoots(_) => json!(ListRootsResult::new(self.roots.clone())),
                InputRequest::CreateMessage(r) => json!(
                    self.sample(r.params)
                        .await
                        .map_err(|_| McpError::Operation)?
                ),
                InputRequest::Elicitation(r) => json!(self.elicit(r.params).await),
                _ => return Err(McpError::Operation),
            };
            answers.insert(key, value);
        }
        Ok(answers)
    }
    fn record(&self, key: &str, value: Value) {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.into(), value);
    }
}
impl ClientHandler for Handler {
    fn get_info(&self) -> ClientConfig {
        let mut caps = ClientCapabilities::default();
        caps.roots = Some(Default::default());
        caps.extensions = Some([(TASKS_EXTENSION_ID.to_owned(), JsonObject::new())].into());
        if self.interactive {
            caps.sampling = Some(Default::default());
            caps.elicitation = Some(
                ElicitationCapability::default()
                    .with_form(Default::default())
                    .with_url(Default::default()),
            );
        }
        ClientConfig::new(
            caps,
            Implementation::new("Agentor", env!("CARGO_PKG_VERSION")),
        )
    }
    async fn list_roots(
        &self,
        _: RequestContext<RoleClient>,
    ) -> Result<ListRootsResult, ErrorData> {
        Ok(ListRootsResult::new(self.roots.clone()))
    }
    async fn create_message(
        &self,
        p: CreateMessageRequestParams,
        ctx: RequestContext<RoleClient>,
    ) -> Result<CreateMessageResult, ErrorData> {
        tokio::select! {r=self.sample(p)=>r,_=ctx.ct.cancelled()=>Err(ErrorData::invalid_request("Cancelled",None))}
    }
    async fn create_elicitation(
        &self,
        p: ElicitRequestParams,
        ctx: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, ErrorData> {
        tokio::select! {r=self.elicit(p)=>Ok(r),_=ctx.ct.cancelled()=>Ok(ElicitResult::new(ElicitationAction::Cancel))}
    }
    async fn on_tool_list_changed(&self, _: NotificationContext<RoleClient>) {
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.record("tools_changed", json!(true))
    }
    async fn on_prompt_list_changed(&self, _: NotificationContext<RoleClient>) {
        self.record("prompts_changed", json!(true))
    }
    async fn on_resource_list_changed(&self, _: NotificationContext<RoleClient>) {
        self.record("resources_changed", json!(true))
    }
    async fn on_progress(&self, p: ProgressNotificationParam, _: NotificationContext<RoleClient>) {
        if let Some(tx) = self.sender() {
            let amount = p.total.map_or_else(
                || p.progress.to_string(),
                |total| format!("{}/{total}", p.progress),
            );
            let _ = tx.send(Host::Progress(format!("{} · {}", self.id, amount)));
        }
        self.record("progress", json!(p))
    }
    async fn on_resource_updated(
        &self,
        p: ResourceUpdatedNotificationParam,
        _: NotificationContext<RoleClient>,
    ) {
        self.record("resource", json!(p))
    }
    async fn on_task_status(
        &self,
        p: TaskStatusNotificationParams,
        _: NotificationContext<RoleClient>,
    ) {
        self.record("task", json!(p))
    }
}
