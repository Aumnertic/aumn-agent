//! Google A2A HTTP/JSON-RPC/SSE client (`A2aClient`) built on `reqwest`, supporting well-known
//! `AgentCard` discovery, unary task submission/polling/cancellation, push notification setup,
//! and incremental Server-Sent Events (`A2aSseSubscription`) streaming.

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderValue};
use reqwest::{Client, Response};
use serde::{Serialize, de::DeserializeOwned};

use crate::a2a_swarm::agent_card::{AgentCard, WELL_KNOWN_AGENT_CARD_PATH};
use crate::a2a_swarm::auth::ClientCredentials;
use crate::a2a_swarm::error::{A2aError, A2aResult};
use crate::a2a_swarm::jsonrpc::{
    A2aStreamEvent, JsonRpcRequest, JsonRpcResponse, PushNotificationSetParams, TaskIdParams,
    TaskQueryParams, TaskSendParams, methods,
};
use crate::a2a_swarm::message::ArtifactAssembler;
use crate::a2a_swarm::task::Task;
use crate::a2a_swarm::webhook::{PushNotificationConfig, TaskPushNotificationConfig};

/// Client configuration for [`A2aClient`].
#[derive(Debug, Clone)]
pub struct A2aClientConfig {
    /// Request timeout for unary RPC and discovery calls.
    pub unary_timeout: Duration,
    /// Optional outbound authentication credentials injected on every request.
    pub credentials: Option<ClientCredentials>,
    /// Custom `User-Agent` header value.
    pub user_agent: String,
}

impl Default for A2aClientConfig {
    fn default() -> Self {
        Self {
            unary_timeout: Duration::from_secs(30),
            credentials: None,
            user_agent: "aumn-agent-a2a/0.2.5".to_owned(),
        }
    }
}

/// Asynchronous Google A2A protocol client.
#[derive(Debug)]
pub struct A2aClient {
    http: Client,
    config: A2aClientConfig,
    next_id: AtomicI64,
}

impl A2aClient {
    /// Creates a new [`A2aClient`] with default configuration.
    pub fn new() -> A2aResult<Self> {
        Self::with_config(A2aClientConfig::default())
    }

    /// Creates a new [`A2aClient`] with explicit [`A2aClientConfig`].
    pub fn with_config(config: A2aClientConfig) -> A2aResult<Self> {
        let http = Client::builder()
            .user_agent(&config.user_agent)
            .build()
            .map_err(|err| A2aError::Transport(format!("failed to build A2A client: {err}")))?;
        Ok(Self {
            http,
            config,
            next_id: AtomicI64::new(1),
        })
    }

    /// Returns a clone of this client configured with outbound [`ClientCredentials`].
    pub fn with_credentials(&self, credentials: ClientCredentials) -> Self {
        let mut cfg = self.config.clone();
        cfg.credentials = Some(credentials);
        Self {
            http: self.http.clone(),
            config: cfg,
            next_id: AtomicI64::new(1),
        }
    }

    /// Discovers and validates a remote peer's [`AgentCard`] from `<base_url>/.well-known/agent.json`.
    pub async fn discover_agent_card(&self, base_url: &str) -> A2aResult<AgentCard> {
        let trimmed = base_url.trim_end_matches('/');
        let url = format!("{trimmed}{WELL_KNOWN_AGENT_CARD_PATH}");
        let headers = self.build_headers("application/json")?;
        let resp = self
            .http
            .get(&url)
            .headers(headers)
            .timeout(self.config.unary_timeout)
            .send()
            .await?;

        if !resp.status().is_success() {
            return Err(A2aError::InvalidAgentResponse(format!(
                "GET `{url}` failed with HTTP status {}",
                resp.status()
            )));
        }
        let card: AgentCard = resp.json().await.map_err(|err| {
            A2aError::InvalidAgentResponse(format!("invalid AgentCard JSON at `{url}`: {err}"))
        })?;
        card.validate()?;
        Ok(card)
    }

    /// Invokes `agent/authenticatedExtendedCard` against `rpc_url`.
    pub async fn fetch_authenticated_extended_card(&self, rpc_url: &str) -> A2aResult<AgentCard> {
        let empty = serde_json::json!({});
        let card: AgentCard = self
            .call_unary(rpc_url, methods::AGENT_AUTHENTICATED_EXTENDED_CARD, &empty)
            .await?;
        card.validate()?;
        Ok(card)
    }

    /// Submits a message via `tasks/send` and returns the resulting [`Task`].
    pub async fn send_task(&self, rpc_url: &str, params: &TaskSendParams) -> A2aResult<Task> {
        self.call_unary(rpc_url, methods::TASKS_SEND, params).await
    }

    /// Polls a task's current state, artifacts, and history via `tasks/get`.
    pub async fn get_task(
        &self,
        rpc_url: &str,
        task_id: impl Into<String>,
        history_length: Option<usize>,
    ) -> A2aResult<Task> {
        let q = TaskQueryParams {
            id: task_id.into(),
            history_length,
            metadata: None,
        };
        self.call_unary(rpc_url, methods::TASKS_GET, &q).await
    }

    /// Cancels an active task via `tasks/cancel`.
    pub async fn cancel_task(
        &self,
        rpc_url: &str,
        task_id: impl Into<String>,
        reason: Option<String>,
    ) -> A2aResult<Task> {
        let metadata = reason.map(|r| {
            let mut m = serde_json::Map::new();
            m.insert("reason".to_owned(), serde_json::Value::String(r));
            m
        });
        let p = TaskIdParams {
            id: task_id.into(),
            metadata,
        };
        self.call_unary(rpc_url, methods::TASKS_CANCEL, &p).await
    }

    /// Registers or updates a push notification webhook via `tasks/pushNotification/set`.
    pub async fn set_push_notification(
        &self,
        rpc_url: &str,
        task_id: impl Into<String>,
        config: PushNotificationConfig,
    ) -> A2aResult<TaskPushNotificationConfig> {
        let params = PushNotificationSetParams {
            id: task_id.into(),
            push_notification_config: config,
        };
        self.call_unary(rpc_url, methods::TASKS_PUSH_NOTIFICATION_SET, &params)
            .await
    }

    /// Fetches the registered push notification webhook config via `tasks/pushNotification/get`.
    pub async fn get_push_notification(
        &self,
        rpc_url: &str,
        task_id: impl Into<String>,
    ) -> A2aResult<TaskPushNotificationConfig> {
        let p = TaskIdParams {
            id: task_id.into(),
            metadata: None,
        };
        self.call_unary(rpc_url, methods::TASKS_PUSH_NOTIFICATION_GET, &p)
            .await
    }

    /// Deletes a push notification webhook registration via `tasks/pushNotification/delete`.
    pub async fn delete_push_notification(
        &self,
        rpc_url: &str,
        task_id: impl Into<String>,
    ) -> A2aResult<bool> {
        let p = TaskIdParams {
            id: task_id.into(),
            metadata: None,
        };
        let val: serde_json::Value = self
            .call_unary(rpc_url, methods::TASKS_PUSH_NOTIFICATION_DELETE, &p)
            .await?;
        Ok(val
            .get("deleted")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false))
    }

    /// Submits a task and opens a live SSE event stream via `tasks/sendSubscribe`.
    pub async fn send_subscribe(
        &self,
        rpc_url: &str,
        params: &TaskSendParams,
    ) -> A2aResult<A2aSseSubscription> {
        self.open_sse_stream(rpc_url, methods::TASKS_SEND_SUBSCRIBE, params)
            .await
    }

    /// Re-attaches an SSE subscription to an existing task via `tasks/resubscribe`.
    pub async fn resubscribe(
        &self,
        rpc_url: &str,
        task_id: impl Into<String>,
    ) -> A2aResult<A2aSseSubscription> {
        let p = TaskIdParams {
            id: task_id.into(),
            metadata: None,
        };
        self.open_sse_stream(rpc_url, methods::TASKS_RESUBSCRIBE, &p)
            .await
    }

    async fn call_unary<P: Serialize, R: DeserializeOwned>(
        &self,
        rpc_url: &str,
        method: &str,
        params: &P,
    ) -> A2aResult<R> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req_envelope = JsonRpcRequest::new(id, method, params)?;
        let headers = self.build_headers("application/json")?;
        let resp = self
            .http
            .post(rpc_url)
            .headers(headers)
            .timeout(self.config.unary_timeout)
            .json(&req_envelope)
            .send()
            .await?;

        let status = resp.status();
        let body_bytes = resp.bytes().await?;
        if let Ok(rpc_resp) = serde_json::from_slice::<JsonRpcResponse>(&body_bytes) {
            return rpc_resp.into_result();
        }
        if status.as_u16() == 401 {
            return Err(A2aError::AuthenticationRequired(format!(
                "HTTP 401 from `{rpc_url}`"
            )));
        }
        if status.as_u16() == 403 {
            return Err(A2aError::AuthorizationDenied(format!(
                "HTTP 403 from `{rpc_url}`"
            )));
        }
        Err(A2aError::InvalidAgentResponse(format!(
            "unexpected non-JSON-RPC HTTP {status} response from `{rpc_url}`"
        )))
    }

    async fn open_sse_stream<P: Serialize>(
        &self,
        rpc_url: &str,
        method: &str,
        params: &P,
    ) -> A2aResult<A2aSseSubscription> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req_envelope = JsonRpcRequest::new(id, method, params)?;
        let headers = self.build_headers("text/event-stream, application/json")?;
        let resp = self
            .http
            .post(rpc_url)
            .headers(headers)
            .json(&req_envelope)
            .send()
            .await?;

        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        if !content_type.contains("text/event-stream") {
            let status = resp.status();
            let bytes = resp.bytes().await?;
            if let Ok(rpc_resp) = serde_json::from_slice::<JsonRpcResponse>(&bytes) {
                let _: serde_json::Value = rpc_resp.into_result()?;
            }
            return Err(A2aError::InvalidAgentResponse(format!(
                "expected `text/event-stream` from `{rpc_url}`, got `{content_type}` (HTTP {status})"
            )));
        }

        Ok(A2aSseSubscription {
            response: resp,
            buffer: Vec::new(),
            finished: false,
        })
    }

    fn build_headers(&self, accept: &str) -> A2aResult<HeaderMap> {
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        let accept_val = HeaderValue::from_str(accept)
            .map_err(|err| A2aError::Internal(format!("invalid Accept header: {err}")))?;
        headers.insert(ACCEPT, accept_val);
        if let Some(creds) = &self.config.credentials {
            creds.apply_headers(&mut headers)?;
        }
        Ok(headers)
    }
}

/// Active Server-Sent Events stream decoding W3C SSE frames into [`A2aStreamEvent`] values.
pub struct A2aSseSubscription {
    response: Response,
    buffer: Vec<u8>,
    finished: bool,
}

impl A2aSseSubscription {
    /// Pulls and decodes the next [`A2aStreamEvent`] from the SSE stream, returning `Ok(None)`
    /// once the stream finishes or emits a final terminal/interrupted event.
    pub async fn next_event(&mut self) -> A2aResult<Option<A2aStreamEvent>> {
        if self.finished {
            return Ok(None);
        }
        loop {
            if let Some(raw_frame) = try_pop_sse_frame(&mut self.buffer) {
                if let Some(data_payload) = extract_sse_data(&raw_frame) {
                    let rpc_resp: JsonRpcResponse = serde_json::from_str(&data_payload)?;
                    let event: A2aStreamEvent = rpc_resp.into_result()?;
                    if event.is_stream_final() {
                        self.finished = true;
                    }
                    return Ok(Some(event));
                }
                continue;
            }

            match self.response.chunk().await? {
                Some(chunk) => {
                    self.buffer.extend_from_slice(&chunk);
                }
                None => {
                    self.finished = true;
                    if !self.buffer.is_empty() {
                        let tail = String::from_utf8_lossy(&self.buffer).into_owned();
                        self.buffer.clear();
                        if let Some(data_payload) = extract_sse_data(&tail) {
                            let rpc_resp: JsonRpcResponse = serde_json::from_str(&data_payload)?;
                            let event: A2aStreamEvent = rpc_resp.into_result()?;
                            return Ok(Some(event));
                        }
                    }
                    return Ok(None);
                }
            }
        }
    }

    /// Drains the entire SSE subscription, reassembling any streamed artifact deltas into an
    /// [`ArtifactAssembler`] alongside the full ordered list of events.
    pub async fn drain_and_assemble(
        mut self,
    ) -> A2aResult<(Vec<A2aStreamEvent>, ArtifactAssembler)> {
        let mut events = Vec::new();
        let mut assembler = ArtifactAssembler::new();
        while let Some(ev) = self.next_event().await? {
            if let A2aStreamEvent::ArtifactUpdate(ref art_ev) = ev {
                assembler.apply_chunk(art_ev.artifact.clone())?;
            }
            events.push(ev);
        }
        Ok((events, assembler))
    }
}

fn try_pop_sse_frame(buf: &mut Vec<u8>) -> Option<String> {
    let mut idx = 0;
    while idx + 1 < buf.len() {
        if buf[idx] == b'\n' && buf[idx + 1] == b'\n' {
            let drained: Vec<u8> = buf.drain(..idx + 2).collect();
            return Some(String::from_utf8_lossy(&drained[..idx]).into_owned());
        }
        if idx + 3 < buf.len()
            && buf[idx] == b'\r'
            && buf[idx + 1] == b'\n'
            && buf[idx + 2] == b'\r'
            && buf[idx + 3] == b'\n'
        {
            let drained: Vec<u8> = buf.drain(..idx + 4).collect();
            return Some(String::from_utf8_lossy(&drained[..idx]).into_owned());
        }
        idx += 1;
    }
    None
}

fn extract_sse_data(frame: &str) -> Option<String> {
    let mut data_lines = Vec::new();
    for raw_line in frame.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    if data_lines.is_empty() {
        None
    } else {
        Some(data_lines.join("\n"))
    }
}
