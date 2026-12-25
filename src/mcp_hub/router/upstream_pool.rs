//! Resilient Multi-Server Upstream MCP Connection Supervisor Pool.
//! Manages concurrent upstream MCP endpoints (Streamable HTTP, loopback host,
//! and custom transports) with per-server concurrency bulkheads, decorrelated
//! jitter exponential backoff auto-reconnect, and fault-isolated fan-out discovery.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::RwLock as StdRwLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::Semaphore;

use crate::mcp_hub::protocol::{
    ImplementationInfo, InitializeParams, JsonRpcError, JsonRpcNotification, JsonRpcRequest,
    JsonRpcResponse, McpProtocolVersion, RequestId, now_epoch_ms,
};
use crate::mcp_hub::server::McpServerHost;
use crate::mcp_hub::server::resources_provider::{
    ListResourcesParams, ReadResourceResult, ResourceDescriptor,
};
use crate::mcp_hub::server::tools_provider::{
    CallToolParams, CallToolResult, ListToolsParams, ListToolsResult, McpToolSpec,
};

/// Transport configuration describing how to reach an upstream MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UpstreamTransportSpec {
    StreamableHttp {
        endpoint_url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
    LoopbackHost,
    VirtualCustom {
        driver_tag: String,
    },
}

/// Declarative configuration for a supervised upstream MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamServerSpec {
    pub server_id: String,
    pub display_name: String,
    pub transport: UpstreamTransportSpec,
    pub connect_timeout_ms: u64,
    pub call_timeout_ms: u64,
    pub max_concurrent_calls: usize,
    pub priority: i32,
    pub max_reconnect_attempts: u32,
    pub base_backoff_ms: u64,
    pub max_backoff_ms: u64,
    pub enabled: bool,
}

impl UpstreamServerSpec {
    pub fn http(server_id: impl Into<String>, endpoint_url: impl Into<String>) -> Self {
        let id = server_id.into();
        Self {
            display_name: id.clone(),
            server_id: id,
            transport: UpstreamTransportSpec::StreamableHttp {
                endpoint_url: endpoint_url.into(),
                headers: BTreeMap::new(),
            },
            connect_timeout_ms: 5_000,
            call_timeout_ms: 20_000,
            max_concurrent_calls: 16,
            priority: 100,
            max_reconnect_attempts: 5,
            base_backoff_ms: 100,
            max_backoff_ms: 10_000,
            enabled: true,
        }
    }

    pub fn loopback(server_id: impl Into<String>, priority: i32) -> Self {
        let id = server_id.into();
        Self {
            display_name: id.clone(),
            server_id: id,
            transport: UpstreamTransportSpec::LoopbackHost,
            connect_timeout_ms: 1_000,
            call_timeout_ms: 10_000,
            max_concurrent_calls: 32,
            priority,
            max_reconnect_attempts: 3,
            base_backoff_ms: 50,
            max_backoff_ms: 1_000,
            enabled: true,
        }
    }
}

/// Lifecycle state of an individual upstream MCP connection slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamConnectionState {
    Disconnected,
    Connecting,
    Healthy,
    Degraded,
    Draining,
}

/// Deterministic SplitMix64 decorrelated-jitter exponential backoff calculator
/// (AWS Architecture "Decorrelated Jitter" formula: `min(cap, rand(base, sleep * 3))`).
#[derive(Debug, Clone)]
pub struct DecorrelatedBackoff {
    base_ms: u64,
    cap_ms: u64,
    current_sleep_ms: u64,
    prng_state: u64,
}

impl DecorrelatedBackoff {
    pub fn new(base_ms: u64, cap_ms: u64, seed: u64) -> Self {
        let clean_base = base_ms.max(10);
        let clean_cap = cap_ms.max(clean_base);
        Self {
            base_ms: clean_base,
            cap_ms: clean_cap,
            current_sleep_ms: clean_base,
            prng_state: seed ^ 0x9E37_79B9_7F4A_7C15,
        }
    }

    pub fn reset(&mut self) {
        self.current_sleep_ms = self.base_ms;
    }

    pub fn next_delay_ms(&mut self) -> u64 {
        let upper = self.current_sleep_ms.saturating_mul(3).max(self.base_ms + 1);
        let span = upper.saturating_sub(self.base_ms);
        let sample = if span == 0 {
            self.base_ms
        } else {
            self.base_ms + (self.next_u64() % (span + 1))
        };
        let clamped = sample.min(self.cap_ms);
        self.current_sleep_ms = clamped;
        clamped
    }

    fn next_u64(&mut self) -> u64 {
        self.prng_state = self.prng_state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.prng_state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// Abstract async upstream MCP client driver.
#[async_trait]
pub trait UpstreamEndpointClient: Send + Sync {
    async fn connect_and_initialize(&self) -> Result<ImplementationInfo, JsonRpcError>;
    async fn ping(&self) -> Result<u64, JsonRpcError>;
    async fn list_all_tools(&self) -> Result<Vec<McpToolSpec>, JsonRpcError>;
    async fn call_tool(
        &self,
        tool_name: &str,
        arguments: Map<String, Value>,
    ) -> Result<CallToolResult, JsonRpcError>;
    async fn list_all_resources(&self) -> Result<Vec<ResourceDescriptor>, JsonRpcError>;
    async fn read_resource(&self, uri: &str) -> Result<ReadResourceResult, JsonRpcError>;
}

/// Streamable HTTP JSON-RPC 2.0 upstream client talking to remote MCP servers.
pub struct HttpJsonRpcUpstreamClient {
    endpoint_url: String,
    static_headers: BTreeMap<String, String>,
    http: reqwest::Client,
    session_id: StdMutex<Option<String>>,
    next_id: AtomicU64,
}

impl HttpJsonRpcUpstreamClient {
    pub fn new(
        endpoint_url: String,
        static_headers: BTreeMap<String, String>,
        timeout: Duration,
    ) -> Result<Self, JsonRpcError> {
        let mut builder = reqwest::Client::builder().timeout(timeout);
        if endpoint_url.contains("://127.0.0.1")
            || endpoint_url.contains("://localhost")
            || endpoint_url.contains("://[::1]")
        {
            builder = builder.no_proxy();
        }
        let http = builder
            .build()
            .map_err(|e| JsonRpcError::internal_error(format!("reqwest init failed: {e}")))?;
        Ok(Self {
            endpoint_url,
            static_headers,
            http,
            session_id: StdMutex::new(None),
            next_id: AtomicU64::new(1),
        })
    }

    async fn send_rpc(&self, method: &str, params: Option<Value>) -> Result<Value, JsonRpcError> {
        let id = RequestId::Number(self.next_id.fetch_add(1, Ordering::Relaxed) as i64);
        let req = JsonRpcRequest::new(id, method, params);
        let mut builder = self
            .http
            .post(&self.endpoint_url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json");
        for (k, v) in &self.static_headers {
            builder = builder.header(k.as_str(), v.as_str());
        }
        if let Some(sid) = self
            .session_id
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            builder = builder.header("Mcp-Session-Id", sid);
        }

        let resp = builder
            .json(&req)
            .send()
            .await
            .map_err(|e| JsonRpcError::timeout(format!("HTTP upstream `{method}` failed: {e}")))?;

        if let Some(hdr_sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            *self.session_id.lock().unwrap_or_else(|p| p.into_inner()) = Some(hdr_sid.to_owned());
        }

        if !resp.status().is_success() {
            return Err(JsonRpcError::internal_error(format!(
                "HTTP upstream status {} on `{method}`",
                resp.status()
            )));
        }
        let rpc_resp: JsonRpcResponse = resp.json().await.map_err(|e| {
            JsonRpcError::parse_error(format!("invalid upstream JSON-RPC response: {e}"))
        })?;
        if let Some(err) = rpc_resp.error {
            return Err(err);
        }
        rpc_resp
            .result
            .ok_or_else(|| JsonRpcError::invalid_params("empty result from upstream"))
    }

    async fn send_initialized_notification(&self) {
        let notif = JsonRpcNotification::new("notifications/initialized", None);
        let mut builder = self
            .http
            .post(&self.endpoint_url)
            .header("Content-Type", "application/json");
        for (k, v) in &self.static_headers {
            builder = builder.header(k.as_str(), v.as_str());
        }
        if let Some(sid) = self
            .session_id
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            builder = builder.header("Mcp-Session-Id", sid);
        }
        let _ = builder.json(&notif).send().await;
    }
}

#[async_trait]
impl UpstreamEndpointClient for HttpJsonRpcUpstreamClient {
    async fn connect_and_initialize(&self) -> Result<ImplementationInfo, JsonRpcError> {
        *self.session_id.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let init_params = serde_json::to_value(InitializeParams {
            protocol_version: McpProtocolVersion::LATEST.as_str().to_owned(),
            capabilities: Default::default(),
            client_info: ImplementationInfo {
                name: "aumn-mcp-multiplexer".to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                title: Some("Aumn MCP Multiplexer".to_owned()),
            },
        })
        .ok();
        let val = self.send_rpc("initialize", init_params).await?;
        self.send_initialized_notification().await;
        let server_info = val
            .get("serverInfo")
            .cloned()
            .unwrap_or_else(|| json!({"name": "remote-mcp", "version": "0.0.0"}));
        serde_json::from_value(server_info)
            .map_err(|e| JsonRpcError::parse_error(format!("bad serverInfo: {e}")))
    }

    async fn ping(&self) -> Result<u64, JsonRpcError> {
        let started = Instant::now();
        let _ = self.send_rpc("ping", None).await?;
        Ok(started.elapsed().as_millis() as u64)
    }

    async fn list_all_tools(&self) -> Result<Vec<McpToolSpec>, JsonRpcError> {
        let mut cursor: Option<String> = None;
        let mut collected = Vec::new();
        for _ in 0..32 {
            let params = serde_json::to_value(ListToolsParams {
                cursor: cursor.clone(),
            })
            .ok();
            let raw = self.send_rpc("tools/list", params).await?;
            let page: ListToolsResult = serde_json::from_value(raw)
                .map_err(|e| JsonRpcError::parse_error(format!("bad ListToolsResult: {e}")))?;
            collected.extend(page.tools);
            match page.next_cursor {
                Some(next) if !next.is_empty() => cursor = Some(next),
                _ => break,
            }
        }
        Ok(collected)
    }

    async fn call_tool(
        &self,
        tool_name: &str,
        arguments: Map<String, Value>,
    ) -> Result<CallToolResult, JsonRpcError> {
        let params = serde_json::to_value(CallToolParams {
            name: tool_name.to_owned(),
            arguments: Some(arguments),
        })
        .ok();
        let raw = self.send_rpc("tools/call", params).await?;
        serde_json::from_value(raw)
            .map_err(|e| JsonRpcError::parse_error(format!("bad CallToolResult: {e}")))
    }

    async fn list_all_resources(&self) -> Result<Vec<ResourceDescriptor>, JsonRpcError> {
        let raw = self
            .send_rpc(
                "resources/list",
                serde_json::to_value(ListResourcesParams::default()).ok(),
            )
            .await?;
        let resources = raw
            .get("resources")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));
        serde_json::from_value(resources)
            .map_err(|e| JsonRpcError::parse_error(format!("bad resources list: {e}")))
    }

    async fn read_resource(&self, uri: &str) -> Result<ReadResourceResult, JsonRpcError> {
        let raw = self
            .send_rpc("resources/read", Some(json!({ "uri": uri })))
            .await?;
        serde_json::from_value(raw)
            .map_err(|e| JsonRpcError::parse_error(format!("bad ReadResourceResult: {e}")))
    }
}

/// Zero-overhead in-process upstream client bridging directly to an embedded
/// `McpServerHost` instance.
pub struct LoopbackHostUpstreamClient {
    host: Arc<McpServerHost>,
    session_id: String,
    next_id: AtomicU64,
}

impl LoopbackHostUpstreamClient {
    pub fn new(host: Arc<McpServerHost>, label: &str) -> Self {
        let sid = format!("loopback-{label}");
        let _ = host.open_session(Some(sid.clone()), 64);
        Self {
            host,
            session_id: sid,
            next_id: AtomicU64::new(1),
        }
    }

    async fn rpc(&self, method: &str, params: Option<Value>) -> Result<Value, JsonRpcError> {
        let session = self
            .host
            .get_session(&self.session_id)
            .ok_or_else(|| JsonRpcError::internal_error("loopback session closed"))?;
        let id = RequestId::Number(self.next_id.fetch_add(1, Ordering::Relaxed) as i64);
        let resp = self
            .host
            .dispatch_request(&session, JsonRpcRequest::new(id, method, params))
            .await;
        if let Some(err) = resp.error {
            return Err(err);
        }
        resp.result
            .ok_or_else(|| JsonRpcError::internal_error("missing loopback result"))
    }
}

#[async_trait]
impl UpstreamEndpointClient for LoopbackHostUpstreamClient {
    async fn connect_and_initialize(&self) -> Result<ImplementationInfo, JsonRpcError> {
        if self.host.get_session(&self.session_id).is_none() {
            let _ = self.host.open_session(Some(self.session_id.clone()), 64);
        }
        let session = self
            .host
            .get_session(&self.session_id)
            .ok_or_else(|| JsonRpcError::internal_error("failed to open loopback session"))?;
        if session.phase() == crate::mcp_hub::server::SessionLifecyclePhase::Uninitialized {
            let val = self
                .rpc(
                    "initialize",
                    Some(json!({
                        "protocolVersion": "2026-01-15",
                        "capabilities": {},
                        "clientInfo": { "name": "aumn-loopback", "version": "1.0" }
                    })),
                )
                .await?;
            self.host.dispatch_notification(
                &session,
                JsonRpcNotification::new("notifications/initialized", None),
            );
            let info = val
                .get("serverInfo")
                .cloned()
                .unwrap_or_else(|| json!({"name": "loopback", "version": "1.0"}));
            return serde_json::from_value(info)
                .map_err(|e| JsonRpcError::internal_error(e.to_string()));
        }
        Ok(ImplementationInfo {
            name: "aumn-loopback-host".to_owned(),
            version: "1.0".to_owned(),
            title: None,
        })
    }

    async fn ping(&self) -> Result<u64, JsonRpcError> {
        let _ = self.rpc("ping", None).await?;
        Ok(0)
    }

    async fn list_all_tools(&self) -> Result<Vec<McpToolSpec>, JsonRpcError> {
        let mut cursor = None;
        let mut all = Vec::new();
        for _ in 0..32 {
            let val = self
                .rpc("tools/list", Some(json!({ "cursor": cursor })))
                .await?;
            let page: ListToolsResult = serde_json::from_value(val)
                .map_err(|e| JsonRpcError::internal_error(e.to_string()))?;
            all.extend(page.tools);
            if page.next_cursor.is_none() {
                break;
            }
            cursor = page.next_cursor;
        }
        Ok(all)
    }

    async fn call_tool(
        &self,
        tool_name: &str,
        arguments: Map<String, Value>,
    ) -> Result<CallToolResult, JsonRpcError> {
        let val = self
            .rpc(
                "tools/call",
                Some(json!({ "name": tool_name, "arguments": arguments })),
            )
            .await?;
        serde_json::from_value(val).map_err(|e| JsonRpcError::internal_error(e.to_string()))
    }

    async fn list_all_resources(&self) -> Result<Vec<ResourceDescriptor>, JsonRpcError> {
        let val = self.rpc("resources/list", None).await?;
        let arr = val
            .get("resources")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));
        serde_json::from_value(arr).map_err(|e| JsonRpcError::internal_error(e.to_string()))
    }

    async fn read_resource(&self, uri: &str) -> Result<ReadResourceResult, JsonRpcError> {
        let val = self
            .rpc("resources/read", Some(json!({ "uri": uri })))
            .await?;
        serde_json::from_value(val).map_err(|e| JsonRpcError::internal_error(e.to_string()))
    }
}

/// Telemetry snapshot for a single supervised upstream slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamSlotSnapshot {
    pub server_id: String,
    pub state: UpstreamConnectionState,
    pub priority: i32,
    pub reconnect_count: u64,
    pub total_calls: u64,
    pub failed_calls: u64,
    pub last_connected_at_ms: Option<i64>,
    pub remote_server_info: Option<ImplementationInfo>,
}

struct SupervisedSlot {
    spec: UpstreamServerSpec,
    client: Arc<dyn UpstreamEndpointClient>,
    bulkhead: Arc<Semaphore>,
    state: StdMutex<UpstreamConnectionState>,
    backoff: StdMutex<DecorrelatedBackoff>,
    remote_info: StdMutex<Option<ImplementationInfo>>,
    reconnect_count: AtomicU64,
    total_calls: AtomicU64,
    failed_calls: AtomicU64,
    last_connected_at_ms: StdMutex<Option<i64>>,
}

/// Multi-server MCP connection pool supervising upstream handshakes,
/// auto-reconnects with decorrelated jitter, and bulkhead-isolated invocation.
#[derive(Clone)]
pub struct UpstreamSupervisorPool {
    slots: Arc<StdRwLock<BTreeMap<String, Arc<SupervisedSlot>>>>,
    loopback_host: Option<Arc<McpServerHost>>,
}

impl std::fmt::Debug for UpstreamSupervisorPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpstreamSupervisorPool")
            .field("server_count", &self.server_ids().len())
            .finish()
    }
}

impl Default for UpstreamSupervisorPool {
    fn default() -> Self {
        Self::new(None)
    }
}

impl UpstreamSupervisorPool {
    pub fn new(loopback_host: Option<Arc<McpServerHost>>) -> Self {
        Self {
            slots: Arc::new(StdRwLock::new(BTreeMap::new())),
            loopback_host,
        }
    }

    pub fn register_server(
        &self,
        spec: UpstreamServerSpec,
        custom_client: Option<Arc<dyn UpstreamEndpointClient>>,
    ) -> Result<(), JsonRpcError> {
        if !spec.enabled {
            return Ok(());
        }
        let id = spec.server_id.trim().to_owned();
        if id.is_empty() {
            return Err(JsonRpcError::invalid_params("upstream `server_id` cannot be empty"));
        }
        let client: Arc<dyn UpstreamEndpointClient> = if let Some(c) = custom_client {
            c
        } else {
            match &spec.transport {
                UpstreamTransportSpec::StreamableHttp {
                    endpoint_url,
                    headers,
                } => Arc::new(HttpJsonRpcUpstreamClient::new(
                    endpoint_url.clone(),
                    headers.clone(),
                    Duration::from_millis(spec.call_timeout_ms.max(250)),
                )?),
                UpstreamTransportSpec::LoopbackHost => {
                    let host = self.loopback_host.clone().ok_or_else(|| {
                        JsonRpcError::invalid_params("no loopback McpServerHost configured on pool")
                    })?;
                    Arc::new(LoopbackHostUpstreamClient::new(host, &id))
                }
                UpstreamTransportSpec::VirtualCustom { driver_tag } => {
                    return Err(JsonRpcError::invalid_params(format!(
                        "custom client implementation required for virtual driver `{driver_tag}`"
                    )));
                }
            }
        };

        let seed = id
            .bytes()
            .fold(0x517C_C1B7_2722_0A95u64, |acc, b| acc.wrapping_mul(31) ^ u64::from(b));
        let slot = Arc::new(SupervisedSlot {
            bulkhead: Arc::new(Semaphore::new(spec.max_concurrent_calls.max(1))),
            backoff: StdMutex::new(DecorrelatedBackoff::new(
                spec.base_backoff_ms,
                spec.max_backoff_ms,
                seed,
            )),
            spec,
            client,
            state: StdMutex::new(UpstreamConnectionState::Disconnected),
            remote_info: StdMutex::new(None),
            reconnect_count: AtomicU64::new(0),
            total_calls: AtomicU64::new(0),
            failed_calls: AtomicU64::new(0),
            last_connected_at_ms: StdMutex::new(None),
        });

        self.slots
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, slot);
        Ok(())
    }

    pub fn unregister_server(&self, server_id: &str) -> bool {
        let removed = self
            .slots
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .remove(server_id);
        if let Some(slot) = removed {
            *slot.state.lock().unwrap_or_else(|p| p.into_inner()) =
                UpstreamConnectionState::Draining;
            true
        } else {
            false
        }
    }

    pub fn server_ids(&self) -> Vec<String> {
        self.slots
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    pub fn server_priority(&self, server_id: &str) -> Option<i32> {
        self.slots
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(server_id)
            .map(|s| s.spec.priority)
    }

    pub fn snapshots(&self) -> Vec<UpstreamSlotSnapshot> {
        self.slots
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .map(|slot| UpstreamSlotSnapshot {
                server_id: slot.spec.server_id.clone(),
                state: *slot.state.lock().unwrap_or_else(|p| p.into_inner()),
                priority: slot.spec.priority,
                reconnect_count: slot.reconnect_count.load(Ordering::Relaxed),
                total_calls: slot.total_calls.load(Ordering::Relaxed),
                failed_calls: slot.failed_calls.load(Ordering::Relaxed),
                last_connected_at_ms: *slot
                    .last_connected_at_ms
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()),
                remote_server_info: slot
                    .remote_info
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone(),
            })
            .collect()
    }

    /// Ensures `server_id` has completed MCP `initialize`, retrying with
    /// decorrelated-jitter exponential backoff up to `max_reconnect_attempts`.
    pub async fn ensure_connected(&self, server_id: &str) -> Result<ImplementationInfo, JsonRpcError> {
        let slot = self.lookup_slot(server_id)?;
        let current_state = *slot.state.lock().unwrap_or_else(|p| p.into_inner());
        if current_state == UpstreamConnectionState::Healthy
            && let Some(info) = slot
                .remote_info
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        {
            return Ok(info);
        }

        *slot.state.lock().unwrap_or_else(|p| p.into_inner()) = UpstreamConnectionState::Connecting;
        let max_attempts = slot.spec.max_reconnect_attempts.max(1);
        let mut last_err = JsonRpcError::internal_error("connection failed");

        for attempt in 0..max_attempts {
            if attempt > 0 {
                slot.reconnect_count.fetch_add(1, Ordering::Relaxed);
                let sleep_ms = slot
                    .backoff
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .next_delay_ms();
                tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
            }
            let timeout_dur = Duration::from_millis(slot.spec.connect_timeout_ms.max(100));
            match tokio::time::timeout(timeout_dur, slot.client.connect_and_initialize()).await {
                Ok(Ok(info)) => {
                    slot.backoff.lock().unwrap_or_else(|p| p.into_inner()).reset();
                    *slot.state.lock().unwrap_or_else(|p| p.into_inner()) =
                        UpstreamConnectionState::Healthy;
                    *slot.remote_info.lock().unwrap_or_else(|p| p.into_inner()) =
                        Some(info.clone());
                    *slot
                        .last_connected_at_ms
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()) = Some(now_epoch_ms());
                    return Ok(info);
                }
                Ok(Err(err)) => last_err = err,
                Err(_) => {
                    last_err = JsonRpcError::timeout(format!(
                        "connect timeout on upstream `{server_id}`"
                    ));
                }
            }
        }

        *slot.state.lock().unwrap_or_else(|p| p.into_inner()) = UpstreamConnectionState::Degraded;
        Err(last_err)
    }

    pub async fn ping_server(&self, server_id: &str) -> Result<u64, JsonRpcError> {
        let _ = self.ensure_connected(server_id).await?;
        let slot = self.lookup_slot(server_id)?;
        match slot.client.ping().await {
            Ok(rtt) => Ok(rtt),
            Err(err) => {
                *slot.state.lock().unwrap_or_else(|p| p.into_inner()) =
                    UpstreamConnectionState::Degraded;
                Err(err)
            }
        }
    }

    /// Discovers tools concurrently across all registered upstream servers.
    /// Faulty servers return `Err` in the map without blocking healthy peers.
    pub async fn discover_all_tools(
        &self,
    ) -> BTreeMap<String, Result<Vec<McpToolSpec>, JsonRpcError>> {
        let ids = self.server_ids();
        let mut set = tokio::task::JoinSet::new();
        for id in ids {
            let pool = self.clone();
            set.spawn(async move {
                let res = pool.list_server_tools(&id).await;
                (id, res)
            });
        }
        let mut out = BTreeMap::new();
        while let Some(joined) = set.join_next().await {
            if let Ok((id, res)) = joined {
                out.insert(id, res);
            }
        }
        out
    }

    pub async fn list_server_tools(
        &self,
        server_id: &str,
    ) -> Result<Vec<McpToolSpec>, JsonRpcError> {
        let _ = self.ensure_connected(server_id).await?;
        let slot = self.lookup_slot(server_id)?;
        let _permit = slot
            .bulkhead
            .acquire()
            .await
            .map_err(|_| JsonRpcError::internal_error("upstream bulkhead closed"))?;
        let timeout_dur = Duration::from_millis(slot.spec.call_timeout_ms.max(100));
        match tokio::time::timeout(timeout_dur, slot.client.list_all_tools()).await {
            Ok(Ok(specs)) => Ok(specs),
            Ok(Err(err)) => {
                *slot.state.lock().unwrap_or_else(|p| p.into_inner()) =
                    UpstreamConnectionState::Degraded;
                Err(err)
            }
            Err(_) => {
                *slot.state.lock().unwrap_or_else(|p| p.into_inner()) =
                    UpstreamConnectionState::Degraded;
                Err(JsonRpcError::timeout(format!(
                    "`tools/list` timed out on `{server_id}`"
                )))
            }
        }
    }

    /// Invokes a tool on `server_id` with bulkhead concurrency limiting and
    /// automatic one-shot reconnect recovery on transport drop.
    pub async fn call_upstream_tool(
        &self,
        server_id: &str,
        raw_tool_name: &str,
        arguments: Map<String, Value>,
    ) -> Result<CallToolResult, JsonRpcError> {
        let _ = self.ensure_connected(server_id).await?;
        let slot = self.lookup_slot(server_id)?;
        slot.total_calls.fetch_add(1, Ordering::Relaxed);
        let _permit = slot
            .bulkhead
            .acquire()
            .await
            .map_err(|_| JsonRpcError::internal_error("upstream bulkhead closed"))?;
        let timeout_dur = Duration::from_millis(slot.spec.call_timeout_ms.max(100));

        match tokio::time::timeout(
            timeout_dur,
            slot.client.call_tool(raw_tool_name, arguments.clone()),
        )
        .await
        {
            Ok(Ok(res)) => return Ok(res),
            Ok(Err(err)) if err.code == -32602 => {
                // InvalidParams is a deterministic caller error; do not reconnect.
                slot.failed_calls.fetch_add(1, Ordering::Relaxed);
                return Err(err);
            }
            _ => {
                *slot.state.lock().unwrap_or_else(|p| p.into_inner()) =
                    UpstreamConnectionState::Degraded;
            }
        }

        // Transparent auto-reconnect + single retry on transient transport failure:
        let _ = self.ensure_connected(server_id).await?;
        match tokio::time::timeout(timeout_dur, slot.client.call_tool(raw_tool_name, arguments))
            .await
        {
            Ok(Ok(res)) => Ok(res),
            Ok(Err(err)) => {
                slot.failed_calls.fetch_add(1, Ordering::Relaxed);
                Err(err)
            }
            Err(_) => {
                slot.failed_calls.fetch_add(1, Ordering::Relaxed);
                Err(JsonRpcError::timeout(format!(
                    "tool `{raw_tool_name}` on `{server_id}` timed out after reconnect"
                )))
            }
        }
    }

    fn lookup_slot(&self, server_id: &str) -> Result<Arc<SupervisedSlot>, JsonRpcError> {
        self.slots
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(server_id)
            .cloned()
            .ok_or_else(|| {
                JsonRpcError::invalid_params(format!("unknown upstream MCP server `{server_id}`"))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn supervisor_pool_discovers_and_calls_loopback_upstream() {
        let host = Arc::new(McpServerHost::default());
        let pool = UpstreamSupervisorPool::new(Some(host));
        let mut spec = UpstreamServerSpec::loopback("local_core", 10);
        spec.base_backoff_ms = 10;
        pool.register_server(spec, None).unwrap();

        let discovered = pool.discover_all_tools().await;
        let tools = discovered.get("local_core").unwrap().as_ref().unwrap();
        assert!(tools.iter().any(|t| t.name == "aumn_echo_transform"));

        let mut args = Map::new();
        args.insert("text".into(), Value::String("pool".into()));
        args.insert("mode".into(), Value::String("uppercase".into()));
        let res = pool
            .call_upstream_tool("local_core", "aumn_echo_transform", args)
            .await
            .unwrap();
        assert!(format!("{:?}", res.content).contains("POOL"));
    }
}
