//! Pure-Tokio (`tokio::net::TcpListener`) Google A2A HTTP/1.1 + JSON-RPC 2.0 + SSE (`text/event-stream`)
//! server supporting `/.well-known/agent.json`, unary `tasks/send`, streaming `tasks/sendSubscribe`,
//! `tasks/resubscribe`, `tasks/get`, `tasks/cancel`, and HMAC push notification webhooks.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;

use crate::a2a_swarm::agent_card::{
    AgentCard, WELL_KNOWN_AGENT_CARD_ALT_PATH, WELL_KNOWN_AGENT_CARD_PATH,
};
use crate::a2a_swarm::auth::{AuthPrincipal, AuthVerifier};
use crate::a2a_swarm::error::{A2aError, A2aResult};
use crate::a2a_swarm::jsonrpc::{
    A2aStreamEvent, JsonRpcId, JsonRpcRequest, JsonRpcResponse, PushNotificationSetParams,
    TaskArtifactUpdateEvent, TaskIdParams, TaskQueryParams, TaskSendParams, TaskStatusUpdateEvent,
    methods,
};
use crate::a2a_swarm::message::{Artifact, Message};
use crate::a2a_swarm::task::{InMemoryTaskStore, Task, TaskState, TaskStore, TaskStoreExt};
use crate::a2a_swarm::webhook::{
    WebhookDispatcher, WebhookDispatcherConfig, WebhookRegistrationStore,
};

/// Context handle passed to [`A2aTaskHandler::handle_task`] for updating task state, streaming
/// artifact deltas, checking cancellation, and firing push webhooks.
#[derive(Clone)]
pub struct A2aTaskEmitter {
    task_id: String,
    context_id: String,
    principal: AuthPrincipal,
    store: Arc<dyn TaskStore>,
    tx: broadcast::Sender<A2aStreamEvent>,
    webhooks: WebhookDispatcher,
    cancel_token: CancellationToken,
}

impl A2aTaskEmitter {
    /// Target task ID.
    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    /// Context / session ID associated with the task.
    pub fn context_id(&self) -> &str {
        &self.context_id
    }

    /// Authenticated caller identity that initiated the task turn.
    pub fn principal(&self) -> &AuthPrincipal {
        &self.principal
    }

    /// Cancellation token tripped when a client invokes `tasks/cancel`.
    pub fn cancellation_token(&self) -> &CancellationToken {
        &self.cancel_token
    }

    /// Returns `true` if cancellation has been requested for this task.
    pub fn is_canceled(&self) -> bool {
        self.cancel_token.is_cancelled()
    }

    /// Loads the latest persisted [`Task`] snapshot.
    pub fn current_task(&self) -> A2aResult<Task> {
        self.store
            .load_task(&self.task_id)?
            .ok_or_else(|| A2aError::TaskNotFound {
                task_id: self.task_id.clone(),
            })
    }

    /// Transitions the task to `next_state` with an optional agent message, persists it,
    /// broadcasts a `TaskStatusUpdateEvent` to SSE subscribers, and fires push webhooks.
    pub async fn emit_status(
        &self,
        next_state: TaskState,
        message: Option<Message>,
    ) -> A2aResult<()> {
        let new_status = self.store.mutate_task(&self.task_id, |sm| {
            sm.transition(next_state, message, None)
        })?;
        let is_final = next_state.is_terminal() || next_state.is_interrupted();
        let ev = A2aStreamEvent::StatusUpdate(TaskStatusUpdateEvent {
            task_id: self.task_id.clone(),
            context_id: self.context_id.clone(),
            status: new_status,
            is_final,
            metadata: None,
        });
        let _ = self.tx.send(ev.clone());
        let _ = self.webhooks.notify_event(&ev).await;
        Ok(())
    }

    /// Applies an [`Artifact`] or incremental chunk (`append` + `last_chunk`), updates the
    /// persisted task, broadcasts a `TaskArtifactUpdateEvent` over SSE, and triggers webhooks.
    pub async fn emit_artifact_chunk(&self, chunk: Artifact) -> A2aResult<()> {
        self.store.mutate_task(&self.task_id, |sm| {
            sm.apply_artifact_chunk(chunk.clone())?;
            Ok(())
        })?;
        let ev = A2aStreamEvent::ArtifactUpdate(TaskArtifactUpdateEvent {
            task_id: self.task_id.clone(),
            context_id: self.context_id.clone(),
            artifact: chunk,
            metadata: None,
        });
        let _ = self.tx.send(ev.clone());
        let _ = self.webhooks.notify_event(&ev).await;
        Ok(())
    }
}

/// Pluggable execution backend implemented by A2A agents and swarm orchestrators.
#[async_trait]
pub trait A2aTaskHandler: Send + Sync + 'static {
    /// Processes an incoming user turn (`message`) for the task referenced by `emitter`.
    ///
    /// Implementations should transition through `TaskState::Working`, emit any artifacts via
    /// [`A2aTaskEmitter::emit_artifact_chunk`], and conclude with `Completed`, `InputRequired`,
    /// `AuthRequired`, or `Failed`.
    async fn handle_task(
        &self,
        message: Message,
        params: TaskSendParams,
        emitter: A2aTaskEmitter,
    ) -> A2aResult<()>;

    /// Optional hook returning a richer [`AgentCard`] for authenticated callers invoking
    /// `agent/authenticatedExtendedCard`.
    async fn authenticated_extended_card(
        &self,
        base_card: &AgentCard,
        _principal: &AuthPrincipal,
    ) -> A2aResult<AgentCard> {
        Ok(base_card.clone())
    }
}

/// Runtime configuration for [`A2aServer`].
#[derive(Debug, Clone)]
pub struct A2aServerConfig {
    /// Maximum allowed HTTP request body size in bytes (default: 4 MiB).
    pub max_body_bytes: usize,
    /// Per-task SSE broadcast ring buffer capacity.
    pub stream_buffer_capacity: usize,
    /// Outbound webhook delivery settings.
    pub webhook_config: WebhookDispatcherConfig,
}

impl Default for A2aServerConfig {
    fn default() -> Self {
        Self {
            max_body_bytes: 4 * 1024 * 1024,
            stream_buffer_capacity: 256,
            webhook_config: WebhookDispatcherConfig::default(),
        }
    }
}

struct ActiveTaskSlot {
    tx: broadcast::Sender<A2aStreamEvent>,
    cancel_token: CancellationToken,
}

struct SharedServerState {
    card: AgentCard,
    handler: Arc<dyn A2aTaskHandler>,
    store: Arc<dyn TaskStore>,
    auth: AuthVerifier,
    webhooks: WebhookDispatcher,
    config: A2aServerConfig,
    active_slots: RwLock<HashMap<String, ActiveTaskSlot>>,
}

impl SharedServerState {
    fn ensure_slot(&self, task_id: &str) -> (broadcast::Sender<A2aStreamEvent>, CancellationToken) {
        if let Ok(read_guard) = self.active_slots.read()
            && let Some(slot) = read_guard.get(task_id)
        {
            return (slot.tx.clone(), slot.cancel_token.clone());
        }
        let mut write_guard = self
            .active_slots
            .write()
            .expect("active_slots RwLock poisoned");
        let entry = write_guard.entry(task_id.to_owned()).or_insert_with(|| {
            let (tx, _) = broadcast::channel(self.config.stream_buffer_capacity.max(16));
            ActiveTaskSlot {
                tx,
                cancel_token: CancellationToken::new(),
            }
        });
        (entry.tx.clone(), entry.cancel_token.clone())
    }
}

/// Handle returned when spawning an [`A2aServer`] in the background.
pub struct A2aServerHandle {
    local_addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    join_handle: tokio::task::JoinHandle<()>,
    webhooks: WebhookDispatcher,
}

impl A2aServerHandle {
    /// Bound local TCP socket address (useful when binding to port `0`).
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Base HTTP URL (`http://<ip>:<port>`) of the running server.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.local_addr)
    }

    /// Reference to the server's [`WebhookDispatcher`] for inspecting registrations or dead-letters.
    pub fn webhook_dispatcher(&self) -> &WebhookDispatcher {
        &self.webhooks
    }

    /// Signals graceful shutdown and awaits termination of the listener loop.
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.join_handle.await;
    }
}

/// Pure-Tokio Google A2A protocol server.
pub struct A2aServer {
    card: AgentCard,
    handler: Arc<dyn A2aTaskHandler>,
    store: Arc<dyn TaskStore>,
    auth: AuthVerifier,
    config: A2aServerConfig,
}

impl A2aServer {
    /// Creates a new [`A2aServer`] backed by an [`InMemoryTaskStore`] and permissive auth.
    pub fn new(card: AgentCard, handler: Arc<dyn A2aTaskHandler>) -> Self {
        Self {
            card,
            handler,
            store: Arc::new(InMemoryTaskStore::new()),
            auth: AuthVerifier::permissive(),
            config: A2aServerConfig::default(),
        }
    }

    /// Attaches a custom [`TaskStore`] (e.g., [`SqliteTaskStore`](crate::a2a_swarm::task::SqliteTaskStore)).
    pub fn with_store(mut self, store: Arc<dyn TaskStore>) -> Self {
        self.store = store;
        self
    }

    /// Attaches an [`AuthVerifier`] to enforce API key, Bearer JWT, or Basic authentication.
    pub fn with_auth(mut self, auth: AuthVerifier) -> Self {
        self.auth = auth;
        self
    }

    /// Overrides server limits and webhook dispatcher tuning.
    pub fn with_config(mut self, config: A2aServerConfig) -> Self {
        self.config = config;
        self
    }

    /// Binds a `TcpListener` on `bind_addr` (e.g., `"127.0.0.1:0"`), rewrites `card.url` if it
    /// used placeholder port `:0`, and spawns the async HTTP/SSE server loop.
    pub async fn spawn(mut self, bind_addr: &str) -> A2aResult<A2aServerHandle> {
        let listener = TcpListener::bind(bind_addr).await?;
        let local_addr = listener.local_addr()?;
        if self.card.url.contains(":0") {
            self.card.url = format!("http://{local_addr}");
        }
        self.card.validate()?;

        let registrations = WebhookRegistrationStore::new();
        let webhooks = WebhookDispatcher::new(registrations, self.config.webhook_config.clone())?;
        let state = Arc::new(SharedServerState {
            card: self.card,
            handler: self.handler,
            store: self.store,
            auth: self.auth,
            webhooks: webhooks.clone(),
            config: self.config,
            active_slots: RwLock::new(HashMap::new()),
        });

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let join_handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accept_res = listener.accept() => {
                        let Ok((stream, _peer)) = accept_res else {
                            continue;
                        };
                        let _ = stream.set_nodelay(true);
                        let st = Arc::clone(&state);
                        tokio::spawn(async move {
                            let _ = handle_connection(stream, st).await;
                        });
                    }
                }
            }
        });

        Ok(A2aServerHandle {
            local_addr,
            shutdown_tx,
            join_handle,
            webhooks,
        })
    }
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn handle_connection(stream: TcpStream, state: Arc<SharedServerState>) -> A2aResult<()> {
    let mut reader = BufReader::new(stream);
    let Some(req) = read_http_request(&mut reader, state.config.max_body_bytes).await? else {
        return Ok(());
    };
    let mut stream = reader.into_inner();

    if req.method.eq_ignore_ascii_case("GET") {
        if req.path == WELL_KNOWN_AGENT_CARD_PATH || req.path == WELL_KNOWN_AGENT_CARD_ALT_PATH {
            let body = serde_json::to_vec_pretty(&state.card)?;
            write_http_response(&mut stream, 200, "application/json", &body).await?;
            return Ok(());
        }
        if req.path == "/healthz" {
            let body = br#"{"status":"ok"}"#;
            write_http_response(&mut stream, 200, "application/json", body).await?;
            return Ok(());
        }
        write_http_response(
            &mut stream,
            404,
            "application/json",
            br#"{"error":"not found"}"#,
        )
        .await?;
        return Ok(());
    }

    if !req.method.eq_ignore_ascii_case("POST") {
        write_http_response(
            &mut stream,
            405,
            "application/json",
            br#"{"error":"method not allowed"}"#,
        )
        .await?;
        return Ok(());
    }

    let rpc_req: JsonRpcRequest = match serde_json::from_slice(&req.body) {
        Ok(parsed) => parsed,
        Err(err) => {
            let resp = JsonRpcResponse::from_error(
                JsonRpcId::Null,
                &A2aError::ParseError(err.to_string()),
            );
            let bytes = serde_json::to_vec(&resp)?;
            write_http_response(&mut stream, 200, "application/json", &bytes).await?;
            return Ok(());
        }
    };

    let req_id = rpc_req.id.clone().unwrap_or(JsonRpcId::Null);
    if let Err(err) = rpc_req.validate_envelope() {
        let bytes = serde_json::to_vec(&JsonRpcResponse::from_error(req_id, &err))?;
        write_http_response(&mut stream, 200, "application/json", &bytes).await?;
        return Ok(());
    }

    let principal = match state
        .auth
        .verify_request(&req.headers, &req.query, Some(&rpc_req.method))
    {
        Ok(p) => p,
        Err(auth_err) => {
            let status = auth_err.code().http_status();
            let bytes = serde_json::to_vec(&JsonRpcResponse::from_error(req_id, &auth_err))?;
            write_http_response(&mut stream, status, "application/json", &bytes).await?;
            return Ok(());
        }
    };

    if methods::is_streaming_method(&rpc_req.method) {
        handle_streaming_rpc(&mut stream, &state, rpc_req, req_id, principal).await
    } else {
        let response = dispatch_unary_rpc(&state, rpc_req, req_id, principal).await;
        let bytes = serde_json::to_vec(&response)?;
        write_http_response(&mut stream, 200, "application/json", &bytes).await
    }
}

async fn dispatch_unary_rpc(
    state: &Arc<SharedServerState>,
    rpc_req: JsonRpcRequest,
    req_id: JsonRpcId,
    principal: AuthPrincipal,
) -> JsonRpcResponse {
    let outcome: A2aResult<serde_json::Value> = async {
        match rpc_req.method.as_str() {
            methods::TASKS_SEND | methods::MESSAGE_SEND => {
                let params: TaskSendParams = rpc_req.parse_params()?;
                let (task_id, emitter, rx_opt) =
                    prepare_task_execution(state, &params, principal, true)?;
                let blocking = params
                    .configuration
                    .as_ref()
                    .and_then(|c| c.blocking)
                    .unwrap_or(true);
                let history_len = params.effective_history_length();
                let include_transitions = state.card.capabilities.state_transition_history;

                let handler = Arc::clone(&state.handler);
                let msg = params.message.clone();
                let join = tokio::spawn(async move {
                    if let Err(err) = handler.handle_task(msg, params, emitter.clone()).await {
                        let _ = emitter
                            .emit_status(
                                TaskState::Failed,
                                Some(Message::agent_text(err.to_string())),
                            )
                            .await;
                    }
                });

                if blocking {
                    let _ = join.await;
                    drop(rx_opt);
                }
                let final_task =
                    state
                        .store
                        .load_task(&task_id)?
                        .ok_or_else(|| A2aError::TaskNotFound {
                            task_id: task_id.clone(),
                        })?;
                Ok(serde_json::to_value(
                    final_task.projected_view(history_len, include_transitions),
                )?)
            }
            methods::TASKS_GET => {
                let q: TaskQueryParams = rpc_req.parse_params()?;
                let task = state
                    .store
                    .load_task(&q.id)?
                    .ok_or(A2aError::TaskNotFound { task_id: q.id })?;
                let view = task.projected_view(
                    q.history_length,
                    state.card.capabilities.state_transition_history,
                );
                Ok(serde_json::to_value(view)?)
            }
            methods::TASKS_CANCEL => {
                let p: TaskIdParams = rpc_req.parse_params()?;
                let (_, cancel_tok) = state.ensure_slot(&p.id);
                cancel_tok.cancel();
                let reason = p
                    .metadata
                    .as_ref()
                    .and_then(|m| m.get("reason"))
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let status = state.store.mutate_task(&p.id, |sm| sm.cancel(reason))?;
                let updated =
                    state
                        .store
                        .load_task(&p.id)?
                        .ok_or_else(|| A2aError::TaskNotFound {
                            task_id: p.id.clone(),
                        })?;
                let (tx, _) = state.ensure_slot(&p.id);
                let ev = A2aStreamEvent::StatusUpdate(TaskStatusUpdateEvent {
                    task_id: updated.id.clone(),
                    context_id: updated.context_id.clone(),
                    status,
                    is_final: true,
                    metadata: None,
                });
                let _ = tx.send(ev.clone());
                let _ = state.webhooks.notify_event(&ev).await;
                Ok(serde_json::to_value(updated)?)
            }
            methods::TASKS_PUSH_NOTIFICATION_SET | methods::TASKS_PUSH_CONFIG_SET => {
                if !state.card.capabilities.push_notifications {
                    return Err(A2aError::PushNotificationNotSupported(
                        "agent card has pushNotifications=false".to_owned(),
                    ));
                }
                let set_params: PushNotificationSetParams = rpc_req.parse_params()?;
                let saved = state
                    .webhooks
                    .registrations()
                    .set(set_params.id, set_params.push_notification_config)?;
                Ok(serde_json::to_value(saved)?)
            }
            methods::TASKS_PUSH_NOTIFICATION_GET | methods::TASKS_PUSH_CONFIG_GET => {
                if !state.card.capabilities.push_notifications {
                    return Err(A2aError::PushNotificationNotSupported(
                        "agent card has pushNotifications=false".to_owned(),
                    ));
                }
                let p: TaskIdParams = rpc_req.parse_params()?;
                let found = state.webhooks.registrations().get(&p.id)?.ok_or_else(|| {
                    A2aError::TaskNotFound {
                        task_id: p.id.clone(),
                    }
                })?;
                Ok(serde_json::to_value(found)?)
            }
            methods::TASKS_PUSH_NOTIFICATION_DELETE => {
                if !state.card.capabilities.push_notifications {
                    return Err(A2aError::PushNotificationNotSupported(
                        "agent card has pushNotifications=false".to_owned(),
                    ));
                }
                let p: TaskIdParams = rpc_req.parse_params()?;
                let removed = state.webhooks.registrations().remove(&p.id)?;
                Ok(serde_json::json!({ "id": p.id, "deleted": removed }))
            }
            methods::AGENT_AUTHENTICATED_EXTENDED_CARD => {
                if !state.card.supports_authenticated_extended_card {
                    return Err(A2aError::UnsupportedOperation(
                        "authenticated extended card is not enabled".to_owned(),
                    ));
                }
                let ext = state
                    .handler
                    .authenticated_extended_card(&state.card, &principal)
                    .await?;
                Ok(serde_json::to_value(ext)?)
            }
            other => Err(A2aError::MethodNotFound {
                method: other.to_owned(),
            }),
        }
    }
    .await;

    match outcome {
        Ok(val) => JsonRpcResponse {
            jsonrpc: "2.0".to_owned(),
            id: req_id,
            result: Some(val),
            error: None,
        },
        Err(err) => JsonRpcResponse::from_error(req_id, &err),
    }
}

async fn handle_streaming_rpc(
    stream: &mut TcpStream,
    state: &Arc<SharedServerState>,
    rpc_req: JsonRpcRequest,
    req_id: JsonRpcId,
    principal: AuthPrincipal,
) -> A2aResult<()> {
    if !state.card.capabilities.streaming {
        let err = A2aError::StreamingNotSupported("agent card has streaming=false".to_owned());
        let bytes = serde_json::to_vec(&JsonRpcResponse::from_error(req_id, &err))?;
        return write_http_response(stream, 200, "application/json", &bytes).await;
    }

    let mut rx = match rpc_req.method.as_str() {
        methods::TASKS_SEND_SUBSCRIBE | methods::MESSAGE_STREAM => {
            let params: TaskSendParams = match rpc_req.parse_params() {
                Ok(p) => p,
                Err(err) => {
                    let bytes = serde_json::to_vec(&JsonRpcResponse::from_error(req_id, &err))?;
                    return write_http_response(stream, 200, "application/json", &bytes).await;
                }
            };
            let (task_id, emitter, rx_opt) =
                match prepare_task_execution(state, &params, principal, true) {
                    Ok(v) => v,
                    Err(err) => {
                        let bytes =
                            serde_json::to_vec(&JsonRpcResponse::from_error(req_id, &err))?;
                        return write_http_response(stream, 200, "application/json", &bytes).await;
                    }
                };
            let sub_rx = rx_opt.expect("subscribed before spawn");

            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
                )
                .await?;
            stream.flush().await?;

            if let Some(initial_task) = state.store.load_task(&task_id)? {
                let init_ev = A2aStreamEvent::StatusUpdate(TaskStatusUpdateEvent {
                    task_id: initial_task.id.clone(),
                    context_id: initial_task.context_id.clone(),
                    status: initial_task.status.clone(),
                    is_final: false,
                    metadata: None,
                });
                write_sse_rpc_frame(stream, &req_id, &init_ev, 0).await?;
            }

            let handler = Arc::clone(&state.handler);
            let msg = params.message.clone();
            tokio::spawn(async move {
                if let Err(err) = handler.handle_task(msg, params, emitter.clone()).await {
                    let _ = emitter
                        .emit_status(
                            TaskState::Failed,
                            Some(Message::agent_text(err.to_string())),
                        )
                        .await;
                }
            });
            sub_rx
        }
        methods::TASKS_RESUBSCRIBE => {
            let p: TaskIdParams = match rpc_req.parse_params() {
                Ok(p) => p,
                Err(err) => {
                    let bytes = serde_json::to_vec(&JsonRpcResponse::from_error(req_id, &err))?;
                    return write_http_response(stream, 200, "application/json", &bytes).await;
                }
            };
            let Some(existing) = state.store.load_task(&p.id)? else {
                let err = A2aError::TaskNotFound { task_id: p.id };
                let bytes = serde_json::to_vec(&JsonRpcResponse::from_error(req_id, &err))?;
                return write_http_response(stream, 200, "application/json", &bytes).await;
            };
            let (tx, _) = state.ensure_slot(&p.id);
            let sub_rx = tx.subscribe();

            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
                )
                .await?;

            let snapshot_ev = A2aStreamEvent::TaskSnapshot(existing.clone());
            write_sse_rpc_frame(stream, &req_id, &snapshot_ev, 0).await?;
            if existing.status.state.is_terminal() || existing.status.state.is_interrupted() {
                return Ok(());
            }
            sub_rx
        }
        other => {
            let err = A2aError::MethodNotFound {
                method: other.to_owned(),
            };
            let bytes = serde_json::to_vec(&JsonRpcResponse::from_error(req_id, &err))?;
            return write_http_response(stream, 200, "application/json", &bytes).await;
        }
    };

    let mut seq = 1_u64;
    while let Ok(ev) = rx.recv().await {
        let done = ev.is_stream_final();
        write_sse_rpc_frame(stream, &req_id, &ev, seq).await?;
        seq += 1;
        if done {
            break;
        }
    }
    Ok(())
}

fn prepare_task_execution(
    state: &Arc<SharedServerState>,
    params: &TaskSendParams,
    principal: AuthPrincipal,
    subscribe: bool,
) -> A2aResult<(
    String,
    A2aTaskEmitter,
    Option<broadcast::Receiver<A2aStreamEvent>>,
)> {
    params.message.validate()?;
    let skill_id = params.skill_id.as_deref();
    for part in &params.message.parts {
        let mime = part.inferred_mime_type();
        if !state.card.accepts_input_mime(mime, skill_id) {
            return Err(A2aError::ContentTypeNotSupported {
                mime_type: mime.to_owned(),
            });
        }
    }
    if !params.accepted_output_modes().is_empty() {
        state
            .card
            .negotiate_output_modes(params.accepted_output_modes(), skill_id)?;
    }
    if params.effective_push_config().is_some() && !state.card.capabilities.push_notifications {
        return Err(A2aError::PushNotificationNotSupported(
            "agent card does not support pushNotifications".to_owned(),
        ));
    }

    let (task_id, context_id) = if let Some(tid) = params.effective_task_id()
        && let Some(existing) = state.store.load_task(tid)?
    {
        state.store.mutate_task(tid, |sm| {
            sm.append_message(params.message.clone())?;
            Ok(())
        })?;
        (existing.id, existing.context_id)
    } else {
        let created = Task::new_submitted(
            params.effective_task_id().map(ToOwned::to_owned),
            params.effective_context_id().map(ToOwned::to_owned),
            params.message.clone(),
            params.metadata.clone(),
        );
        let ids = (created.id.clone(), created.context_id.clone());
        state.store.save_task(&created)?;
        ids
    };

    if let Some(push_cfg) = params.effective_push_config() {
        state
            .webhooks
            .registrations()
            .set(task_id.clone(), push_cfg.clone())?;
    }

    let (tx, cancel_token) = state.ensure_slot(&task_id);
    let rx_opt = subscribe.then(|| tx.subscribe());
    let emitter = A2aTaskEmitter {
        task_id: task_id.clone(),
        context_id,
        principal,
        store: Arc::clone(&state.store),
        tx,
        webhooks: state.webhooks.clone(),
        cancel_token,
    };
    Ok((task_id, emitter, rx_opt))
}

async fn write_sse_rpc_frame(
    stream: &mut TcpStream,
    req_id: &JsonRpcId,
    event: &A2aStreamEvent,
    seq: u64,
) -> A2aResult<()> {
    let envelope = JsonRpcResponse::success(req_id.clone(), event)?;
    let json = serde_json::to_string(&envelope)?;
    let frame = format!("id: {seq}\nevent: message\ndata: {json}\n\n");
    stream.write_all(frame.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> A2aResult<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        _ => "Internal Server Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    Ok(())
}

async fn read_http_request(
    reader: &mut BufReader<TcpStream>,
    max_body_bytes: usize,
) -> A2aResult<Option<ParsedHttpRequest>> {
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line).await?;
    if n == 0 {
        return Ok(None);
    }
    let mut parts = request_line.trim_end().split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| A2aError::InvalidRequest("empty HTTP request line".to_owned()))?
        .to_owned();
    let raw_target = parts
        .next()
        .ok_or_else(|| A2aError::InvalidRequest("missing HTTP request target".to_owned()))?;

    let (path, query) = split_path_and_query(raw_target);
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).await?;
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }

    let body = if headers
        .get("transfer-encoding")
        .is_some_and(|te| te.to_ascii_lowercase().contains("chunked"))
    {
        read_chunked_body(reader, max_body_bytes).await?
    } else if let Some(cl_raw) = headers.get("content-length") {
        let len: usize = cl_raw.parse().map_err(|_| {
            A2aError::InvalidRequest(format!("invalid Content-Length `{cl_raw}`"))
        })?;
        if len > max_body_bytes {
            return Err(A2aError::InvalidRequest(format!(
                "HTTP body size {len} exceeds limit {max_body_bytes}"
            )));
        }
        let mut buf = vec![0_u8; len];
        reader.read_exact(&mut buf).await?;
        buf
    } else {
        Vec::new()
    };

    Ok(Some(ParsedHttpRequest {
        method,
        path,
        query,
        headers,
        body,
    }))
}

async fn read_chunked_body(
    reader: &mut BufReader<TcpStream>,
    max_body_bytes: usize,
) -> A2aResult<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        reader.read_line(&mut size_line).await?;
        let hex_part = size_line
            .trim()
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let chunk_len = usize::from_str_radix(hex_part, 16).map_err(|_| {
            A2aError::InvalidRequest(format!("invalid chunk size `{hex_part}`"))
        })?;
        if chunk_len == 0 {
            let mut trailer = String::new();
            let _ = reader.read_line(&mut trailer).await?;
            break;
        }
        if out.len().saturating_add(chunk_len) > max_body_bytes {
            return Err(A2aError::InvalidRequest(
                "chunked body exceeded max_body_bytes".to_owned(),
            ));
        }
        let prev = out.len();
        out.resize(prev + chunk_len, 0);
        reader.read_exact(&mut out[prev..]).await?;
        let mut crlf = [0_u8; 2];
        reader.read_exact(&mut crlf).await?;
    }
    Ok(out)
}

fn split_path_and_query(raw_target: &str) -> (String, HashMap<String, String>) {
    let Some((path, q_str)) = raw_target.split_once('?') else {
        return (raw_target.to_owned(), HashMap::new());
    };
    let mut query = HashMap::new();
    for pair in q_str.split('&') {
        if pair.is_empty() {
            continue;
        }
        if let Some((k, v)) = pair.split_once('=') {
            query.insert(k.to_owned(), v.to_owned());
        } else {
            query.insert(pair.to_owned(), String::new());
        }
    }
    (path.to_owned(), query)
}
