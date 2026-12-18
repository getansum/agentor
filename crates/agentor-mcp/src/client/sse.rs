//! Pre-Streamable HTTP transport. rmcp owns JSON-RPC and negotiation. The
//! endpoint event selects the POST URL, never the origin or credentials.
use super::{McpError, RoleClient};
use eventsource_stream::{Event, Eventsource};
use futures_util::{StreamExt, stream::BoxStream};
use reqwest::{Client, Url};
use rmcp::{
    service::{RxJsonRpcMessage, TxJsonRpcMessage},
    transport::Transport,
};

pub(super) struct Legacy {
    client: Client,
    endpoint: Url,
    token: Option<String>,
    events: BoxStream<'static, Option<Event>>,
}
impl Legacy {
    pub async fn open(url: &str, token: Option<String>) -> Result<Self, McpError> {
        let base = Url::parse(url).map_err(|_| McpError::Connect)?;
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| McpError::Connect)?;
        let mut get = client
            .get(base.clone())
            .header("Accept", "text/event-stream");
        if let Some(token) = &token {
            get = get.bearer_auth(token)
        }
        let response = get.send().await.map_err(|_| McpError::Connect)?;
        if !response.status().is_success()
            || !response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| {
                    v.split(';')
                        .next()
                        .is_some_and(|t| t.trim().eq_ignore_ascii_case("text/event-stream"))
                })
        {
            return Err(McpError::Connect);
        }
        let mut events = response
            .bytes_stream()
            .eventsource()
            .map(Result::ok)
            .boxed();
        while let Some(Some(event)) = events.next().await {
            if event.event != "endpoint" {
                continue;
            }
            let endpoint = base.join(&event.data).map_err(|_| McpError::Connect)?;
            if endpoint.origin() != base.origin()
                || !endpoint.username().is_empty()
                || endpoint.password().is_some()
                || endpoint.fragment().is_some()
            {
                return Err(McpError::Connect);
            }
            return Ok(Self {
                client,
                endpoint,
                token,
                events,
            });
        }
        Err(McpError::Connect)
    }
}
impl Transport<RoleClient> for Legacy {
    type Error = McpError;
    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), McpError>> + Send + 'static {
        let mut post = self.client.post(self.endpoint.clone()).json(&item);
        if let Some(token) = &self.token {
            post = post.bearer_auth(token)
        }
        async move {
            if post.send().await.is_ok_and(|r| r.status().is_success()) {
                Ok(())
            } else {
                Err(McpError::Operation)
            }
        }
    }
    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        while let Some(Some(event)) = self.events.next().await {
            if event.event == "message" {
                return serde_json::from_str(&event.data).ok();
            }
        }
        None
    }
    async fn close(&mut self) -> Result<(), McpError> {
        self.events = futures_util::stream::empty().boxed();
        Ok(())
    }
}
