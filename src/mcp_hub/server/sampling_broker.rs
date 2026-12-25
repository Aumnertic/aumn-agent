//! Bidirectional server-to-client request broker supporting MCP
//! `sampling/createMessage` and `roots/list` with recursion depth guards,
//! token budgets, sliding-window rate limiting, and local fallback sampling.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::oneshot;

use crate::mcp_hub::protocol::{
    ClientCapabilities, ContentBlock, JsonRpcError, JsonRpcRequest, JsonRpcResponse, RequestId,
    Role, now_epoch_ms,
};
use crate::mcp_hub::server::progress_cancel::{OutboundPacketSink, ServerOutboundPacket};

/// Hint advising the client which model family or identifier is preferred for a
/// `sampling/createMessage` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelHint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Normalized `[0.0, 1.0]` multi-objective model selection preferences for MCP
/// sampling calls.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPreferences {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<ModelHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_priority: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed_priority: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intelligence_priority: Option<f64>,
}

impl ModelPreferences {
    pub fn validate(&self) -> Result<(), JsonRpcError> {
        for (label, opt) in [
            ("costPriority", self.cost_priority),
            ("speedPriority", self.speed_priority),
            ("intelligencePriority", self.intelligence_priority),
        ] {
            if let Some(val) = opt
                && (!val.is_finite() || !(0.0..=1.0).contains(&val))
            {
                return Err(JsonRpcError::invalid_params(format!(
                    "`modelPreferences.{label}` must lie within [0.0, 1.0]"
                )));
            }
        }
        Ok(())
    }
}

/// Context inclusion scope requested during `sampling/createMessage`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum IncludeContext {
    #[default]
    None,
    ThisServer,
    AllServers,
}

/// Individual turn inside a `sampling/createMessage` prompt sequence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SamplingMessage {
    pub role: Role,
    pub content: ContentBlock,
}

/// Parameters for `sampling/createMessage`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateMessageParams {
    pub messages: Vec<SamplingMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_preferences: Option<ModelPreferences>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_context: Option<IncludeContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    pub max_tokens: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stop_sequences: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
}

/// Result returned from `sampling/createMessage`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateMessageResult {
    pub role: Role,
    pub content: ContentBlock,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
}

/// Filesystem or project workspace root advertised by a client via `roots/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootEntry {
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Result returned by a client for `roots/list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListRootsResult {
    pub roots: Vec<RootEntry>,
}

/// Guardrail configuration protecting against runaway recursive sampling loops
/// or unbounded token/prompt drain from nested tool calls.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SamplingSafetyPolicy {
    pub max_recursion_depth: u32,
    pub max_tokens_per_call: u32,
    pub max_tokens_per_session: u64,
    pub max_calls_per_minute: usize,
    pub max_prompt_chars: usize,
    pub request_timeout_ms: u64,
}

impl Default for SamplingSafetyPolicy {
    fn default() -> Self {
        Self {
            max_recursion_depth: 3,
            max_tokens_per_call: 8_192,
            max_tokens_per_session: 128_000,
            max_calls_per_minute: 30,
            max_prompt_chars: 256_000,
            request_timeout_ms: 30_000,
        }
    }
}

/// Optional local fallback sampler invoked when a headless client does not
/// declare `capabilities.sampling` (or when server-side loopback sampling is
/// explicitly configured).
#[async_trait]
pub trait LocalFallbackSampler: Send + Sync {
    async fn create_message(
        &self,
        session_id: &str,
        params: CreateMessageParams,
    ) -> Result<CreateMessageResult, JsonRpcError>;
}

#[derive(Debug, Default)]
struct SessionSamplingBudget {
    tokens_requested: u64,
    recent_call_timestamps_ms: VecDeque<i64>,
    active_depth: u32,
}

struct PendingClientCall {
    session_id: String,
    tx: oneshot::Sender<JsonRpcResponse>,
}

/// Correlates server-originated JSON-RPC requests (`sampling/createMessage`,
/// `roots/list`) with inbound client responses across multiplexed sessions.
#[derive(Clone)]
pub struct ClientRequestBroker {
    policy: SamplingSafetyPolicy,
    seq: Arc<AtomicU64>,
    pending: Arc<StdMutex<BTreeMap<String, PendingClientCall>>>,
    budgets: Arc<StdMutex<BTreeMap<String, SessionSamplingBudget>>>,
    fallback_sampler: Option<Arc<dyn LocalFallbackSampler>>,
}

impl std::fmt::Debug for ClientRequestBroker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientRequestBroker")
            .field("policy", &self.policy)
            .field("has_fallback", &self.fallback_sampler.is_some())
            .finish()
    }
}

impl Default for ClientRequestBroker {
    fn default() -> Self {
        Self::new(SamplingSafetyPolicy::default(), None)
    }
}

impl ClientRequestBroker {
    pub fn new(
        policy: SamplingSafetyPolicy,
        fallback_sampler: Option<Arc<dyn LocalFallbackSampler>>,
    ) -> Self {
        Self {
            policy,
            seq: Arc::new(AtomicU64::new(1)),
            pending: Arc::new(StdMutex::new(BTreeMap::new())),
            budgets: Arc::new(StdMutex::new(BTreeMap::new())),
            fallback_sampler,
        }
    }

    pub fn policy(&self) -> &SamplingSafetyPolicy {
        &self.policy
    }

    /// Resolves a `JsonRpcResponse` sent from the client back to a waiting
    /// server-initiated call (`sampling/createMessage` or `roots/list`).
    pub fn resolve_client_response(&self, session_id: &str, response: JsonRpcResponse) -> bool {
        let Some(id) = &response.id else {
            return false;
        };
        let key = id.as_key();
        let entry = {
            let mut guard = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.get(&key).is_some_and(|p| p.session_id == session_id) {
                guard.remove(&key)
            } else {
                None
            }
        };
        if let Some(pending) = entry {
            let _ = pending.tx.send(response);
            true
        } else {
            false
        }
    }

    /// Aborts all pending server-to-client requests for `session_id` when the
    /// session terminates.
    pub fn clear_session(&self, session_id: &str) {
        {
            let mut guard = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.retain(|_, pending| pending.session_id != session_id);
        }
        {
            let mut budgets = self
                .budgets
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            budgets.remove(session_id);
        }
    }

    /// Validates safety guardrails and executes `sampling/createMessage`
    /// against the connected client (or `LocalFallbackSampler` if configured
    /// and the client lacks `sampling` capability).
    pub async fn request_sampling(
        &self,
        session_id: &str,
        client_caps: &ClientCapabilities,
        sink: &OutboundPacketSink,
        params: CreateMessageParams,
        recursion_depth: u32,
    ) -> Result<CreateMessageResult, JsonRpcError> {
        self.validate_sampling_params(&params, recursion_depth)?;
        self.acquire_budget(session_id, u64::from(params.max_tokens))?;

        let outcome = if client_caps.sampling.is_some() {
            let raw_params = serde_json::to_value(&params).map_err(|err| {
                JsonRpcError::internal_error(format!("failed to encode sampling params: {err}"))
            })?;
            let result_val = self
                .call_client(session_id, sink, "sampling/createMessage", Some(raw_params))
                .await?;
            serde_json::from_value::<CreateMessageResult>(result_val).map_err(|err| {
                JsonRpcError::invalid_params(format!(
                    "client returned malformed `CreateMessageResult`: {err}"
                ))
            })
        } else if let Some(fallback) = &self.fallback_sampler {
            fallback.create_message(session_id, params).await
        } else {
            Err(JsonRpcError::capability_unsupported(
                "client does not advertise `sampling` capability and no fallback sampler is configured",
            ))
        };

        self.release_depth(session_id);
        outcome
    }

    /// Queries workspace roots from a connected client supporting `roots`.
    pub async fn request_roots_list(
        &self,
        session_id: &str,
        client_caps: &ClientCapabilities,
        sink: &OutboundPacketSink,
    ) -> Result<ListRootsResult, JsonRpcError> {
        if client_caps.roots.is_none() {
            return Err(JsonRpcError::capability_unsupported("client.roots"));
        }
        let result_val = self.call_client(session_id, sink, "roots/list", None).await?;
        serde_json::from_value::<ListRootsResult>(result_val).map_err(|err| {
            JsonRpcError::invalid_params(format!("malformed `ListRootsResult` from client: {err}"))
        })
    }

    async fn call_client(
        &self,
        session_id: &str,
        sink: &OutboundPacketSink,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, JsonRpcError> {
        let next_num = self.seq.fetch_add(1, Ordering::Relaxed);
        let req_id = RequestId::String(format!("srv-{session_id}-{next_num}"));
        let key = req_id.as_key();
        let (tx, rx) = oneshot::channel();

        {
            let mut guard = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.insert(
                key.clone(),
                PendingClientCall {
                    session_id: session_id.to_owned(),
                    tx,
                },
            );
        }

        let request = JsonRpcRequest::new(req_id.clone(), method, params);
        if !sink.send(ServerOutboundPacket::ServerRequest(request)).await {
            let mut guard = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.remove(&key);
            return Err(JsonRpcError::internal_error(
                "client outbound transport closed while sending server request",
            ));
        }

        let timeout_dur = Duration::from_millis(self.policy.request_timeout_ms.max(100));
        let response = match tokio::time::timeout(timeout_dur, rx).await {
            Ok(Ok(resp)) => resp,
            Ok(Err(_)) => {
                return Err(JsonRpcError::internal_error(
                    "client request channel closed before response arrived",
                ));
            }
            Err(_) => {
                let mut guard = self
                    .pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.remove(&key);
                let _ = sink.try_notify(
                    "notifications/cancelled",
                    Some(serde_json::json!({
                        "requestId": req_id,
                        "reason": "server-to-client request timed out",
                    })),
                );
                return Err(JsonRpcError::timeout(format!(
                    "client did not respond to `{method}` within {} ms",
                    self.policy.request_timeout_ms
                )));
            }
        };

        if let Some(err) = response.error {
            return Err(err);
        }
        response.result.ok_or_else(|| {
            JsonRpcError::invalid_params("client response omitted both `result` and `error`")
        })
    }

    fn validate_sampling_params(
        &self,
        params: &CreateMessageParams,
        recursion_depth: u32,
    ) -> Result<(), JsonRpcError> {
        if recursion_depth >= self.policy.max_recursion_depth {
            return Err(JsonRpcError::rate_limited(format!(
                "sampling recursion depth {recursion_depth} exceeds max {}",
                self.policy.max_recursion_depth
            )));
        }
        if params.messages.is_empty() {
            return Err(JsonRpcError::invalid_params(
                "`sampling/createMessage` requires at least one message",
            ));
        }
        if params.max_tokens == 0 || params.max_tokens > self.policy.max_tokens_per_call {
            return Err(JsonRpcError::invalid_params(format!(
                "`maxTokens` ({}) must be in 1..={}",
                params.max_tokens, self.policy.max_tokens_per_call
            )));
        }
        if let Some(prefs) = &params.model_preferences {
            prefs.validate()?;
        }
        if let Some(temp) = params.temperature
            && (!temp.is_finite() || !(0.0..=2.0).contains(&temp))
        {
            return Err(JsonRpcError::invalid_params(
                "`temperature` must be finite and within [0.0, 2.0]",
            ));
        }

        let mut total_chars = params.system_prompt.as_ref().map_or(0, String::len);
        for msg in &params.messages {
            if let ContentBlock::Text { text, .. } = &msg.content {
                total_chars = total_chars.saturating_add(text.len());
            }
        }
        if total_chars > self.policy.max_prompt_chars {
            return Err(JsonRpcError::invalid_params(format!(
                "sampling prompt length {total_chars} chars exceeds max {}",
                self.policy.max_prompt_chars
            )));
        }
        Ok(())
    }

    fn acquire_budget(&self, session_id: &str, max_tokens: u64) -> Result<(), JsonRpcError> {
        let now = now_epoch_ms();
        let mut guard = self
            .budgets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let budget = guard.entry(session_id.to_owned()).or_default();

        if budget.active_depth >= self.policy.max_recursion_depth {
            return Err(JsonRpcError::rate_limited(
                "concurrent sampling depth limit exceeded for session",
            ));
        }
        while budget
            .recent_call_timestamps_ms
            .front()
            .is_some_and(|ts| (now - *ts) > 60_000)
        {
            budget.recent_call_timestamps_ms.pop_front();
        }
        if budget.recent_call_timestamps_ms.len() >= self.policy.max_calls_per_minute {
            return Err(JsonRpcError::rate_limited(format!(
                "sampling rate limit ({}/min) exceeded for session",
                self.policy.max_calls_per_minute
            )));
        }
        if budget.tokens_requested.saturating_add(max_tokens) > self.policy.max_tokens_per_session {
            return Err(JsonRpcError::rate_limited(format!(
                "session sampling token budget ({}) exhausted",
                self.policy.max_tokens_per_session
            )));
        }

        budget.tokens_requested = budget.tokens_requested.saturating_add(max_tokens);
        budget.recent_call_timestamps_ms.push_back(now);
        budget.active_depth += 1;
        Ok(())
    }

    fn release_depth(&self, session_id: &str) {
        let mut guard = self
            .budgets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(budget) = guard.get_mut(session_id) {
            budget.active_depth = budget.active_depth.saturating_sub(1);
        }
    }
}

/// Session-scoped handle passed into `ToolExecutionContext` so tools can invoke
/// `sampling/createMessage` or `roots/list` on the active client session.
#[derive(Clone, Debug)]
pub struct SamplingHandle {
    session_id: String,
    client_caps: ClientCapabilities,
    sink: OutboundPacketSink,
    broker: ClientRequestBroker,
    recursion_depth: u32,
}

impl SamplingHandle {
    pub fn new(
        session_id: String,
        client_caps: ClientCapabilities,
        sink: OutboundPacketSink,
        broker: ClientRequestBroker,
        recursion_depth: u32,
    ) -> Self {
        Self {
            session_id,
            client_caps,
            sink,
            broker,
            recursion_depth,
        }
    }

    pub fn client_supports_sampling(&self) -> bool {
        self.client_caps.sampling.is_some()
    }

    pub async fn create_message(
        &self,
        params: CreateMessageParams,
    ) -> Result<CreateMessageResult, JsonRpcError> {
        self.broker
            .request_sampling(
                &self.session_id,
                &self.client_caps,
                &self.sink,
                params,
                self.recursion_depth,
            )
            .await
    }

    pub async fn list_roots(&self) -> Result<ListRootsResult, JsonRpcError> {
        self.broker
            .request_roots_list(&self.session_id, &self.client_caps, &self.sink)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_hub::protocol::SamplingClientCapability;

    #[tokio::test]
    async fn bidirectional_sampling_correlates_client_response() {
        let broker = ClientRequestBroker::default();
        let (sink, mut rx) = OutboundPacketSink::channel(16);
        let mut caps = ClientCapabilities::default();
        caps.sampling = Some(SamplingClientCapability {});

        let broker_responder = broker.clone();
        tokio::spawn(async move {
            if let Some(ServerOutboundPacket::ServerRequest(req)) = rx.recv().await {
                assert_eq!(req.method, "sampling/createMessage");
                let reply = JsonRpcResponse::success(
                    req.id,
                    serde_json::json!({
                        "role": "assistant",
                        "content": { "type": "text", "text": "sampled summary" },
                        "model": "claude-sonnet-4-6",
                        "stopReason": "endTurn"
                    }),
                );
                assert!(broker_responder.resolve_client_response("s1", reply));
            }
        });

        let params = CreateMessageParams {
            messages: vec![SamplingMessage {
                role: Role::User,
                content: ContentBlock::text("Summarize logs"),
            }],
            model_preferences: Some(ModelPreferences {
                hints: vec![ModelHint {
                    name: Some("sonnet".into()),
                }],
                cost_priority: Some(0.3),
                speed_priority: Some(0.5),
                intelligence_priority: Some(0.8),
            }),
            system_prompt: None,
            include_context: Some(IncludeContext::ThisServer),
            temperature: Some(0.2),
            max_tokens: 256,
            stop_sequences: Vec::new(),
            metadata: None,
        };
        let res = broker
            .request_sampling("s1", &caps, &sink, params, 0)
            .await
            .unwrap();
        assert_eq!(res.model, "claude-sonnet-4-6");
    }
}
