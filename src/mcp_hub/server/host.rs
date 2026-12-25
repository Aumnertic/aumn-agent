//! Full MCP 2025/2026 Server Host session registry and JSON-RPC 2.0 dispatcher.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::RwLock as StdRwLock;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::progress_cancel::{
    CancelledNotificationParams, InFlightRegistry, LoggingLevel, OutboundPacketSink,
    ProgressSender, ServerOutboundPacket, SessionStructuredLogger, SetLevelParams,
};
use super::prompts_completion::{
    CompleteParams, GetPromptParams, ListPromptsParams, PromptsAndCompletionCatalog,
};
use super::resources_provider::{
    ListResourcesParams, ReadResourceParams, ResourceUpdatedNotificationParams, ResourcesCatalog,
    SubscribeResourceParams, SubscriptionManager, UnsubscribeResourceParams,
};
use super::sampling_broker::{
    ClientRequestBroker, CreateMessageParams, CreateMessageResult, ListRootsResult,
    LocalFallbackSampler, SamplingHandle, SamplingSafetyPolicy,
};
use super::tools_provider::{
    CallToolParams, ListToolsParams, McpToolHandler, McpToolSpec, ToolExecutionContext,
    ToolsCatalog,
};
use crate::mcp_hub::protocol::{
    ClientCapabilities, CursorCodec, ImplementationInfo, InboundWireFrame, InitializeParams,
    InitializeResult, JsonRpcError, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
    McpProtocolVersion, ParsedWirePayload, ServerCapabilities, now_epoch_ms, parse_wire_payload,
};

/// Lifecycle phase of an individual connected MCP client session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionLifecyclePhase {
    Uninitialized,
    Initializing,
    Ready,
    Terminated,
}

#[derive(Debug)]
struct SessionMutableState {
    phase: SessionLifecyclePhase,
    protocol_version: McpProtocolVersion,
    client_info: Option<ImplementationInfo>,
    client_capabilities: ClientCapabilities,
}

/// Active MCP Server session tracking negotiated capabilities, logging filter,
/// and outbound notification/request sink.
#[derive(Debug)]
pub struct McpServerSession {
    session_id: String,
    state: StdMutex<SessionMutableState>,
    outbound: OutboundPacketSink,
    logger: SessionStructuredLogger,
    created_at_ms: i64,
    last_active_at_ms: AtomicI64,
    requests_handled: AtomicU64,
}

impl McpServerSession {
    fn new(session_id: String, outbound: OutboundPacketSink) -> Self {
        let now = now_epoch_ms();
        let logger = SessionStructuredLogger::new(LoggingLevel::Info, outbound.clone());
        Self {
            session_id,
            state: StdMutex::new(SessionMutableState {
                phase: SessionLifecyclePhase::Uninitialized,
                protocol_version: McpProtocolVersion::LATEST,
                client_info: None,
                client_capabilities: ClientCapabilities::default(),
            }),
            outbound,
            logger,
            created_at_ms: now,
            last_active_at_ms: AtomicI64::new(now),
            requests_handled: AtomicU64::new(0),
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn outbound_sink(&self) -> &OutboundPacketSink {
        &self.outbound
    }

    pub fn logger(&self) -> &SessionStructuredLogger {
        &self.logger
    }

    pub fn phase(&self) -> SessionLifecyclePhase {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .phase
    }

    pub fn protocol_version(&self) -> McpProtocolVersion {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .protocol_version
    }

    pub fn client_capabilities(&self) -> ClientCapabilities {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .client_capabilities
            .clone()
    }

    pub fn client_info(&self) -> Option<ImplementationInfo> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .client_info
            .clone()
    }

    pub fn created_at_ms(&self) -> i64 {
        self.created_at_ms
    }

    pub fn last_active_at_ms(&self) -> i64 {
        self.last_active_at_ms.load(Ordering::Relaxed)
    }

    pub fn requests_handled(&self) -> u64 {
        self.requests_handled.load(Ordering::Relaxed)
    }

    fn touch(&self) {
        self.last_active_at_ms
            .store(now_epoch_ms(), Ordering::Relaxed);
    }
}

/// Configuration for `McpServerHost`.
#[derive(Debug, Clone)]
pub struct McpServerHostConfig {
    pub server_name: String,
    pub server_version: String,
    pub server_title: Option<String>,
    pub instructions: Option<String>,
    pub cursor_secret: Vec<u8>,
    pub page_size: usize,
    pub max_subscriptions_per_session: usize,
    pub progress_throttle_ms: i64,
    pub sampling_policy: SamplingSafetyPolicy,
}

impl Default for McpServerHostConfig {
    fn default() -> Self {
        Self {
            server_name: "aumn-agent-mcp-host".to_owned(),
            server_version: env!("CARGO_PKG_VERSION").to_owned(),
            server_title: Some("Aumn-Agent MCP 2026 Server Host".to_owned()),
            instructions: Some(
                "Exposes Aumn-Agent tools, knowledge resources, and structured workflow prompts."
                    .to_owned(),
            ),
            cursor_secret: b"aumn-agent-mcp-cursor-hmac-v1".to_vec(),
            page_size: 50,
            max_subscriptions_per_session: 256,
            progress_throttle_ms: 25,
            sampling_policy: SamplingSafetyPolicy::default(),
        }
    }
}

/// Transport-agnostic MCP 2025/2026 Server Host managing sessions, catalogs,
/// subscriptions, cancellations, progress streams, and bidirectional sampling.
#[derive(Clone, Debug)]
pub struct McpServerHost {
    cfg: McpServerHostConfig,
    cursor_codec: CursorCodec,
    capabilities: ServerCapabilities,
    tools: ToolsCatalog,
    resources: ResourcesCatalog,
    prompts: PromptsAndCompletionCatalog,
    subscriptions: SubscriptionManager,
    inflight: InFlightRegistry,
    sampling_broker: ClientRequestBroker,
    sessions: Arc<StdRwLock<BTreeMap<String, Arc<McpServerSession>>>>,
}

impl Default for McpServerHost {
    fn default() -> Self {
        Self::new(McpServerHostConfig::default(), None)
    }
}

impl McpServerHost {
    pub fn new(
        cfg: McpServerHostConfig,
        fallback_sampler: Option<Arc<dyn LocalFallbackSampler>>,
    ) -> Self {
        let cursor_codec = CursorCodec::new(cfg.cursor_secret.clone());
        let page_size = cfg.page_size;
        let max_subs = cfg.max_subscriptions_per_session;
        let sampling_broker =
            ClientRequestBroker::new(cfg.sampling_policy.clone(), fallback_sampler);

        Self {
            cfg,
            cursor_codec,
            capabilities: ServerCapabilities::full_mcp_2026(),
            tools: ToolsCatalog::with_builtins(page_size),
            resources: ResourcesCatalog::with_builtins(page_size),
            prompts: PromptsAndCompletionCatalog::with_builtins(page_size),
            subscriptions: SubscriptionManager::new(max_subs),
            inflight: InFlightRegistry::default(),
            sampling_broker,
            sessions: Arc::new(StdRwLock::new(BTreeMap::new())),
        }
    }

    pub fn tools(&self) -> &ToolsCatalog {
        &self.tools
    }

    pub fn resources(&self) -> &ResourcesCatalog {
        &self.resources
    }

    pub fn prompts(&self) -> &PromptsAndCompletionCatalog {
        &self.prompts
    }

    pub fn subscriptions(&self) -> &SubscriptionManager {
        &self.subscriptions
    }

    pub fn inflight(&self) -> &InFlightRegistry {
        &self.inflight
    }

    pub fn sampling_broker(&self) -> &ClientRequestBroker {
        &self.sampling_broker
    }

    /// Creates and registers a new client session together with its outbound
    /// packet stream receiver.
    pub fn open_session(
        &self,
        custom_id: Option<String>,
        channel_capacity: usize,
    ) -> (Arc<McpServerSession>, mpsc::Receiver<ServerOutboundPacket>) {
        let id = custom_id.unwrap_or_else(|| Uuid::new_v4().to_string());
        let (sink, rx) = OutboundPacketSink::channel(channel_capacity);
        let session = Arc::new(McpServerSession::new(id.clone(), sink));
        self.sessions
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, Arc::clone(&session));
        (session, rx)
    }

    pub fn get_session(&self, session_id: &str) -> Option<Arc<McpServerSession>> {
        self.sessions
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .cloned()
    }

    pub fn active_session_count(&self) -> usize {
        self.sessions
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Terminates a session, cancelling in-flight requests and cleaning up
    /// subscriptions and pending sampling callbacks.
    pub fn close_session(&self, session_id: &str) -> bool {
        let removed = self
            .sessions
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session_id);
        if let Some(session) = removed {
            session
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .phase = SessionLifecyclePhase::Terminated;
            self.inflight
                .cancel_all_for_session(session_id, "session closed");
            self.subscriptions.clear_session(session_id);
            self.sampling_broker.clear_session(session_id);
            true
        } else {
            false
        }
    }

    /// Registers a tool and broadcasts `notifications/tools/list_changed` to
    /// all ready sessions.
    pub fn register_tool_and_notify(
        &self,
        spec: McpToolSpec,
        handler: Arc<dyn McpToolHandler>,
    ) -> Result<bool, JsonRpcError> {
        let replaced = self.tools.register(spec, handler)?;
        self.notify_tools_list_changed();
        Ok(replaced)
    }

    pub fn notify_tools_list_changed(&self) {
        self.broadcast_ready("notifications/tools/list_changed", None);
    }

    pub fn notify_resources_list_changed(&self) {
        self.broadcast_ready("notifications/resources/list_changed", None);
    }

    pub fn notify_prompts_list_changed(&self) {
        self.broadcast_ready("notifications/prompts/list_changed", None);
    }

    /// Emits `notifications/resources/updated` to every session subscribed to `uri`.
    pub fn notify_resource_updated(&self, uri: &str) -> usize {
        let subscribers = self.subscriptions.subscribers_for_uri(uri);
        if subscribers.is_empty() {
            return 0;
        }
        let payload = serde_json::to_value(ResourceUpdatedNotificationParams {
            uri: uri.to_owned(),
        })
        .ok();
        let guard = self
            .sessions
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut delivered = 0usize;
        for sess_id in subscribers {
            if let Some(sess) = guard.get(&sess_id)
                && sess
                    .outbound
                    .try_notify("notifications/resources/updated", payload.clone())
            {
                delivered += 1;
            }
        }
        delivered
    }

    pub async fn request_client_sampling(
        &self,
        session_id: &str,
        params: CreateMessageParams,
    ) -> Result<CreateMessageResult, JsonRpcError> {
        let session = self
            .get_session(session_id)
            .ok_or_else(|| JsonRpcError::invalid_request("unknown session"))?;
        self.sampling_broker
            .request_sampling(
                session_id,
                &session.client_capabilities(),
                session.outbound_sink(),
                params,
                0,
            )
            .await
    }

    pub async fn request_client_roots(
        &self,
        session_id: &str,
    ) -> Result<ListRootsResult, JsonRpcError> {
        let session = self
            .get_session(session_id)
            .ok_or_else(|| JsonRpcError::invalid_request("unknown session"))?;
        self.sampling_broker
            .request_roots_list(
                session_id,
                &session.client_capabilities(),
                session.outbound_sink(),
            )
            .await
    }

    /// Parses and dispatches a raw JSON-RPC 2.0 single or batch wire payload
    /// against `session_id`, returning an encoded JSON response string when one
    /// or more request responses were produced.
    pub async fn handle_wire_payload(&self, session_id: &str, raw: &str) -> Option<String> {
        let Some(session) = self.get_session(session_id) else {
            let resp = JsonRpcResponse::failure(
                None,
                JsonRpcError::invalid_request(format!("unknown MCP session `{session_id}`")),
            );
            return serde_json::to_string(&resp).ok();
        };

        let parsed = match parse_wire_payload(raw) {
            Ok(p) => p,
            Err(err) => {
                let resp = JsonRpcResponse::failure(None, err);
                return serde_json::to_string(&resp).ok();
            }
        };

        match parsed {
            ParsedWirePayload::Single(frame) => {
                let resp = self.dispatch_frame(&session, frame).await?;
                serde_json::to_string(&resp).ok()
            }
            ParsedWirePayload::Batch(frames) => {
                let mut responses = Vec::new();
                for frame in frames {
                    if let Some(resp) = self.dispatch_frame(&session, frame).await {
                        responses.push(resp);
                    }
                }
                if responses.is_empty() {
                    None
                } else {
                    serde_json::to_string(&responses).ok()
                }
            }
        }
    }

    pub async fn dispatch_frame(
        &self,
        session: &Arc<McpServerSession>,
        frame: InboundWireFrame,
    ) -> Option<JsonRpcResponse> {
        session.touch();
        match frame {
            InboundWireFrame::Request(req) => Some(self.dispatch_request(session, req).await),
            InboundWireFrame::Notification(notif) => {
                self.dispatch_notification(session, notif);
                None
            }
            InboundWireFrame::Response(resp) => {
                self.sampling_broker
                    .resolve_client_response(session.session_id(), resp);
                None
            }
            InboundWireFrame::Invalid { id, error } => Some(JsonRpcResponse::failure(id, error)),
        }
    }

    pub async fn dispatch_request(
        &self,
        session: &Arc<McpServerSession>,
        req: JsonRpcRequest,
    ) -> JsonRpcResponse {
        session.requests_handled.fetch_add(1, Ordering::Relaxed);
        let req_id = req.id.clone();

        let guard = match self
            .inflight
            .register(session.session_id(), req_id.clone(), &req.method)
        {
            Ok(g) => g,
            Err(dup_msg) => {
                return JsonRpcResponse::failure(
                    Some(req_id),
                    JsonRpcError::invalid_request(dup_msg),
                );
            }
        };

        if guard.is_cancelled() {
            let reason = guard
                .cancel_reason()
                .unwrap_or_else(|| "request cancelled".to_owned());
            return JsonRpcResponse::failure(Some(req_id), JsonRpcError::cancelled(reason));
        }

        let phase = session.phase();
        if phase == SessionLifecyclePhase::Terminated {
            return JsonRpcResponse::failure(
                Some(req_id),
                JsonRpcError::invalid_request("session is terminated"),
            );
        }
        if phase == SessionLifecyclePhase::Uninitialized
            && req.method != "initialize"
            && req.method != "ping"
        {
            return JsonRpcResponse::failure(
                Some(req_id),
                JsonRpcError::session_not_initialized(),
            );
        }

        let progress_sender = req.progress_token().map(|tok| {
            ProgressSender::new(
                tok,
                session.outbound_sink().clone(),
                self.cfg.progress_throttle_ms,
            )
        });

        let result: Result<Value, JsonRpcError> = async {
            match req.method.as_str() {
                "initialize" => self.handle_initialize(session, req.params),
                "ping" => Ok(json!({})),
                "tools/list" => {
                    let params: ListToolsParams = parse_optional_params(req.params)?;
                    self.tools
                        .list_paginated(&params, &self.cursor_codec, session.protocol_version())
                        .and_then(to_json_val)
                }
                "tools/call" => {
                    let params: CallToolParams = parse_required_params(req.params, "tools/call")?;
                    let sampling = SamplingHandle::new(
                        session.session_id().to_owned(),
                        session.client_capabilities(),
                        session.outbound_sink().clone(),
                        self.sampling_broker.clone(),
                        0,
                    );
                    let ctx = ToolExecutionContext {
                        session_id: session.session_id().to_owned(),
                        request_id: req_id.clone(),
                        protocol_version: session.protocol_version(),
                        cancellation: guard.cancellation_token(),
                        progress: progress_sender,
                        logger: Some(session.logger().clone()),
                        sampling: Some(sampling),
                    };
                    self.tools
                        .call_tool(params, ctx)
                        .await
                        .and_then(to_json_val)
                }
                "resources/list" => {
                    let params: ListResourcesParams = parse_optional_params(req.params)?;
                    self.resources
                        .list_resources(&params, &self.cursor_codec)
                        .and_then(to_json_val)
                }
                "resources/templates/list" => {
                    let params: ListResourcesParams = parse_optional_params(req.params)?;
                    self.resources
                        .list_templates(&params, &self.cursor_codec)
                        .and_then(to_json_val)
                }
                "resources/read" => {
                    let params: ReadResourceParams =
                        parse_required_params(req.params, "resources/read")?;
                    self.resources
                        .read_resource(&params.uri)
                        .await
                        .and_then(to_json_val)
                }
                "resources/subscribe" => {
                    let params: SubscribeResourceParams =
                        parse_required_params(req.params, "resources/subscribe")?;
                    self.subscriptions
                        .subscribe(session.session_id(), &params.uri)
                        .map(|_| json!({}))
                }
                "resources/unsubscribe" => {
                    let params: UnsubscribeResourceParams =
                        parse_required_params(req.params, "resources/unsubscribe")?;
                    self.subscriptions
                        .unsubscribe(session.session_id(), &params.uri);
                    Ok(json!({}))
                }
                "prompts/list" => {
                    let params: ListPromptsParams = parse_optional_params(req.params)?;
                    self.prompts
                        .list_prompts(&params, &self.cursor_codec)
                        .and_then(to_json_val)
                }
                "prompts/get" => {
                    let params: GetPromptParams =
                        parse_required_params(req.params, "prompts/get")?;
                    self.prompts.get_prompt(&params).and_then(to_json_val)
                }
                "completion/complete" => {
                    let params: CompleteParams =
                        parse_required_params(req.params, "completion/complete")?;
                    let known_uris = self.resources.known_resource_uris();
                    self.prompts
                        .complete(&params, &known_uris)
                        .and_then(to_json_val)
                }
                "logging/setLevel" => {
                    let params: SetLevelParams =
                        parse_required_params(req.params, "logging/setLevel")?;
                    session.logger().set_level(params.level);
                    Ok(json!({}))
                }
                "sampling/createMessage" => {
                    let params: CreateMessageParams =
                        parse_required_params(req.params, "sampling/createMessage")?;
                    self.sampling_broker
                        .request_sampling(
                            session.session_id(),
                            &session.client_capabilities(),
                            session.outbound_sink(),
                            params,
                            0,
                        )
                        .await
                        .and_then(to_json_val)
                }
                unknown => Err(JsonRpcError::method_not_found(unknown)),
            }
        }
        .await;

        match result {
            Ok(val) => JsonRpcResponse::success(req_id, val),
            Err(err) => JsonRpcResponse::failure(Some(req_id), err),
        }
    }

    pub fn dispatch_notification(
        &self,
        session: &Arc<McpServerSession>,
        notif: JsonRpcNotification,
    ) {
        match notif.method.as_str() {
            "notifications/initialized" => {
                let mut guard = session
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if guard.phase == SessionLifecyclePhase::Initializing {
                    guard.phase = SessionLifecyclePhase::Ready;
                }
            }
            "notifications/cancelled" => {
                if let Some(params_val) = notif.params
                    && let Ok(parsed) =
                        serde_json::from_value::<CancelledNotificationParams>(params_val)
                {
                    self.inflight.cancel_request(
                        session.session_id(),
                        &parsed.request_id,
                        parsed.reason,
                    );
                }
            }
            "notifications/progress" | "notifications/roots/list_changed" => {}
            _ => {}
        }
    }

    fn handle_initialize(
        &self,
        session: &Arc<McpServerSession>,
        raw_params: Option<Value>,
    ) -> Result<Value, JsonRpcError> {
        let params: InitializeParams = parse_required_params(raw_params, "initialize")?;
        let negotiated = McpProtocolVersion::negotiate(&params.protocol_version);

        {
            let mut guard = session
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.phase != SessionLifecyclePhase::Uninitialized {
                return Err(JsonRpcError::invalid_request(
                    "`initialize` may only be called once per session",
                ));
            }
            guard.phase = SessionLifecyclePhase::Initializing;
            guard.protocol_version = negotiated;
            guard.client_info = Some(params.client_info);
            guard.client_capabilities = params.capabilities;
        }

        let result = InitializeResult {
            protocol_version: negotiated.as_str().to_owned(),
            capabilities: self.capabilities.clone(),
            server_info: ImplementationInfo {
                name: self.cfg.server_name.clone(),
                version: self.cfg.server_version.clone(),
                title: self.cfg.server_title.clone(),
            },
            instructions: self.cfg.instructions.clone(),
        };
        to_json_val(result)
    }

    fn broadcast_ready(&self, method: &str, params: Option<Value>) {
        let guard = self
            .sessions
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for sess in guard.values() {
            let phase = sess.phase();
            if matches!(
                phase,
                SessionLifecyclePhase::Initializing | SessionLifecyclePhase::Ready
            ) {
                let _ = sess.outbound.try_notify(method, params.clone());
            }
        }
    }
}

fn parse_optional_params<T: Default + for<'de> Deserialize<'de>>(
    raw: Option<Value>,
) -> Result<T, JsonRpcError> {
    match raw {
        None => Ok(T::default()),
        Some(v) => serde_json::from_value(v)
            .map_err(|err| JsonRpcError::invalid_params(format!("invalid params: {err}"))),
    }
}

fn parse_required_params<T: for<'de> Deserialize<'de>>(
    raw: Option<Value>,
    method: &str,
) -> Result<T, JsonRpcError> {
    let val = raw.ok_or_else(|| {
        JsonRpcError::invalid_params(format!("missing required `params` for `{method}`"))
    })?;
    serde_json::from_value(val).map_err(|err| {
        JsonRpcError::invalid_params(format!("invalid `params` for `{method}`: {err}"))
    })
}

fn to_json_val<T: Serialize>(value: T) -> Result<Value, JsonRpcError> {
    serde_json::to_value(value)
        .map_err(|err| JsonRpcError::internal_error(format!("response serialization failed: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn full_mcp_server_lifecycle_dispatch_flow() {
        let host = McpServerHost::default();
        let (sess, mut rx) = host.open_session(Some("s-e2e".into()), 32);

        // Pre-initialize tool list must be rejected:
        let pre_resp = host
            .handle_wire_payload("s-e2e", r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
            .await
            .unwrap();
        assert!(pre_resp.contains("-32004"));

        // Initialize handshake:
        let init_resp = host
            .handle_wire_payload(
                "s-e2e",
                r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test-cli","version":"1.0"}}}"#,
            )
            .await
            .unwrap();
        assert!(init_resp.contains("2025-06-18"));
        assert!(
            host.handle_wire_payload(
                "s-e2e",
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            )
            .await
            .is_none()
        );
        assert_eq!(sess.phase(), SessionLifecyclePhase::Ready);

        // Subscribe + resource update broadcast:
        let _ = host
            .handle_wire_payload(
                "s-e2e",
                r#"{"jsonrpc":"2.0","id":3,"method":"resources/subscribe","params":{"uri":"aumn://system/manifest"}}"#,
            )
            .await;
        assert_eq!(host.notify_resource_updated("aumn://system/manifest"), 1);
        assert!(matches!(
            rx.recv().await.unwrap(),
            ServerOutboundPacket::Notification(_)
        ));
    }
}
