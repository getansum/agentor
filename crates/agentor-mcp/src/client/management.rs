use super::*;
use rmcp::model::{
    CancelTaskParams, GetTaskParams, ProtocolVersion, SubscriptionFilter, TaskPayload,
    UpdateTaskParams,
};
use std::sync::atomic::Ordering;
use tokio::sync::mpsc;

impl McpClient {
    pub fn requests(&mut self, id: &str) -> mpsc::UnboundedReceiver<Host> {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.host.lock().unwrap_or_else(|e| e.into_inner()) = Some((id.into(), tx));
        rx
    }
    pub fn check_tool(&self, id: &str, name: &str) -> Result<(), McpError> {
        if self.config.server(id).is_none() {
            return Err(McpError::UnknownServer);
        }
        if self.disabled.contains(id) || self.denied.contains(&(id.into(), name.into())) {
            return Err(McpError::Disabled);
        }
        Ok(())
    }
    pub fn status(&self) -> Value {
        let mut rows = Vec::new();
        for id in self.servers() {
            let connection = self.connections.get(id).filter(|c| !c.is_closed());
            let state = if self.disabled.contains(id) {
                "disabled"
            } else if connection.is_some() {
                "connected"
            } else if self.failures.contains_key(id) {
                "failed"
            } else {
                "disconnected"
            };
            let denied = self
                .denied
                .iter()
                .filter(|(s, _)| s == id)
                .map(|(_, t)| t)
                .collect::<Vec<_>>();
            let events = connection.map(|c| {
                c.service()
                    .events
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            });
            let protocol = connection
                .and_then(|c| c.peer_info())
                .map(|info| info.protocol_version.to_string());
            rows.push(json!({
                "server":id,"state":state,"protocol":protocol,
                "auth":self.config.auth_status(id).unwrap_or("unavailable"),
                "error":self.failures.get(id),"denied":denied,"events":events
            }));
        }
        Value::Array(rows)
    }
    /// Operator-only, session-local controls. Never dispatched from model input.
    pub async fn manage(&mut self, command: &str) -> Result<Value, McpError> {
        let args = command.split_whitespace().collect::<Vec<_>>();
        if matches!(args.as_slice(), [] | ["list"]) {
            return Ok(self.status());
        }
        let [op, id, rest @ ..] = args.as_slice() else {
            return Err(McpError::InvalidCommand);
        };
        let id = *id;
        if self.config.server(id).is_none() {
            return Err(McpError::UnknownServer);
        }
        match (*op, rest) {
            ("disable", []) => {
                self.disabled.insert(id.into());
                self.connections.remove(id);
            }
            ("enable", []) => {
                self.disabled.remove(id);
            }
            ("disconnect", []) => {
                self.connections.remove(id);
                self.failures.remove(id);
            }
            ("connect" | "reconnect", []) => {
                if *op == "reconnect" {
                    self.connections.remove(id);
                }
                self.connection(id).await?;
            }
            ("auth" | "logout", []) => {
                self.connections.remove(id);
                if *op == "auth" {
                    self.config.login(id).await?
                } else {
                    self.config.logout(id).await?
                }
                self.failures.remove(id);
            }
            ("deny" | "allow", [tool]) => {
                let key = (id.into(), (*tool).into());
                if *op == "deny" {
                    self.denied.insert(key);
                } else {
                    self.denied.remove(&key);
                }
            }
            ("tools", []) => return Ok(Value::Array(self.index(id).await?)),
            _ => return Err(McpError::InvalidCommand),
        }
        Ok(self.status())
    }
    pub async fn index(&mut self, id: &str) -> Result<Vec<Value>, McpError> {
        let c = self.connection(id).await?;
        let generation = c.service().generation.load(Ordering::Acquire);
        let mut tools = c
            .service()
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if tools.is_none() {
            let mut entries = Vec::new();
            let mut seen = BTreeSet::new();
            let mut cursor = None;
            loop {
                let page = c
                    .list_tools(
                        cursor.map(|v| PaginatedRequestParams::default().with_cursor(Some(v))),
                    )
                    .await?;
                for tool in page.tools {
                    entries.push(json!({
                        "server":id,"tool":tool.name,
                        "description":tool.description,"input_schema":tool.input_schema
                    }));
                }
                let Some(next) = page.next_cursor else { break };
                if !seen.insert(next.clone()) {
                    return Err(McpError::Operation);
                }
                cursor = Some(next);
            }
            let mut cache = c.service().cache.lock().unwrap_or_else(|e| e.into_inner());
            if generation == c.service().generation.load(Ordering::Acquire) {
                *cache = Some(entries.clone());
            }
            tools = Some(entries);
        }
        let mut tools = tools.unwrap_or_default();
        tools.retain(|t| {
            self.check_tool(id, t["tool"].as_str().unwrap_or_default())
                .is_ok()
        });
        Ok(tools)
    }
    pub async fn complete(
        &mut self,
        id: &str,
        prompt: bool,
        target: String,
        argument: String,
        value: String,
    ) -> Result<Value, McpError> {
        let c = self.connection(id).await?;
        if prompt {
            response(c.complete_prompt_argument(target, argument, value, None)).await
        } else {
            response(c.complete_resource_argument(target, argument, value, None)).await
        }
    }
    pub async fn task(&mut self, id: &str, task: String, cancel: bool) -> Result<Value, McpError> {
        let c = self.connection(id).await?;
        if cancel {
            c.cancel_task(CancelTaskParams::new(task)).await?;
            Ok(json!({"cancelled":true}))
        } else {
            let result = c.get_task(GetTaskParams::new(&task)).await?;
            if let TaskPayload::InputRequired { input_requests } = result.task.payload {
                let answers = c.service().inputs(input_requests).await?;
                c.update_task(UpdateTaskParams::new(&task, answers)).await?;
                return response(c.get_task(GetTaskParams::new(task))).await;
            }
            Ok(json!(result))
        }
    }
    /// Replace the active resource filter. Empty input stops the stream.
    pub async fn subscribe(&mut self, id: &str, uris: Vec<String>) -> Result<Value, McpError> {
        let c = self.connection(id).await?;
        let h = c.service();
        if c.peer_info()
            .is_some_and(|info| info.protocol_version != ProtocolVersion::V_2026_07_28)
        {
            return legacy_subscribe(c, uris.into_iter().collect()).await;
        }
        let mut filter = SubscriptionFilter::new();
        let (next, ack) = if uris.is_empty() {
            (None, json!({}))
        } else {
            filter.resource_subscriptions = Some(uris);
            let mut stream = c.listen(filter).await?;
            let ack = json!(stream.acknowledged());
            let events = h.events.clone();
            let task = tokio::spawn(async move {
                while let Ok(Some(event)) = stream.next().await {
                    events
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert("subscription".into(), json!(event));
                }
            });
            (Some(task.abort_handle()), ack)
        };
        if let Some(old) = std::mem::replace(
            &mut *h.subscription.lock().unwrap_or_else(|e| e.into_inner()),
            next,
        ) {
            old.abort()
        }
        Ok(ack)
    }
}

#[allow(deprecated)] // resources/subscribe is the negotiated 2025 protocol.
async fn legacy_subscribe(c: &Connection, requested: BTreeSet<String>) -> Result<Value, McpError> {
    use rmcp::model::{SubscribeRequestParams, UnsubscribeRequestParams};
    let active = || {
        c.service()
            .legacy_uris
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    };
    let current = active().clone();
    for uri in current.difference(&requested) {
        c.unsubscribe(UnsubscribeRequestParams::new(uri)).await?;
        active().remove(uri);
    }
    for uri in requested.difference(&current) {
        c.subscribe(SubscribeRequestParams::new(uri)).await?;
        active().insert(uri.clone());
    }
    Ok(json!({"resourceSubscriptions":requested}))
}
