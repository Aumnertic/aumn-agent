//! Typed JSON-RPC 2.0 wire envelopes, Google A2A RPC method parameters, and Server-Sent Event
//! (`TaskStatusUpdateEvent`, `TaskArtifactUpdateEvent`) streaming payloads.

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};

use crate::a2a_swarm::error::{A2aError, A2aResult, JsonRpcErrorObject};
use crate::a2a_swarm::message::{Artifact, Message};
use crate::a2a_swarm::task::{Task, TaskStatus};
use crate::a2a_swarm::webhook::{PushNotificationConfig, TaskPushNotificationConfig};

/// Required `jsonrpc` version string (`"2.0"`).
pub const JSONRPC_VERSION: &str = "2.0";

/// Canonical Google A2A RPC method names (including v0.1 `tasks/*` and v0.2+ `message/*` aliases).
pub mod methods {
    /// Synchronously or asynchronously submit a message to a new or existing task.
    pub const TASKS_SEND: &str = "tasks/send";
    /// v0.2+ alias for `tasks/send`.
    pub const MESSAGE_SEND: &str = "message/send";
    /// Submit a message and subscribe to live SSE status & artifact update events.
    pub const TASKS_SEND_SUBSCRIBE: &str = "tasks/sendSubscribe";
    /// v0.2+ alias for `tasks/sendSubscribe`.
    pub const MESSAGE_STREAM: &str = "message/stream";
    /// Re-attach an SSE subscription stream to an already running task.
    pub const TASKS_RESUBSCRIBE: &str = "tasks/resubscribe";
    /// Poll a task's current status, artifacts, and message history.
    pub const TASKS_GET: &str = "tasks/get";
    /// Request cancellation of an in-flight task.
    pub const TASKS_CANCEL: &str = "tasks/cancel";
    /// Register or update a push notification webhook for a task.
    pub const TASKS_PUSH_NOTIFICATION_SET: &str = "tasks/pushNotification/set";
    /// v0.2+ alias for setting push notification config.
    pub const TASKS_PUSH_CONFIG_SET: &str = "tasks/pushNotificationConfig/set";
    /// Retrieve the registered push notification webhook config for a task.
    pub const TASKS_PUSH_NOTIFICATION_GET: &str = "tasks/pushNotification/get";
    /// v0.2+ alias for getting push notification config.
    pub const TASKS_PUSH_CONFIG_GET: &str = "tasks/pushNotificationConfig/get";
    /// Delete a registered push notification webhook config for a task.
    pub const TASKS_PUSH_NOTIFICATION_DELETE: &str = "tasks/pushNotification/delete";
    /// Fetch the authenticated extended [`AgentCard`](crate::a2a_swarm::agent_card::AgentCard).
    pub const AGENT_AUTHENTICATED_EXTENDED_CARD: &str = "agent/authenticatedExtendedCard";

    /// Returns `true` if `method` initiates an SSE streaming response rather than unary JSON.
    pub fn is_streaming_method(method: &str) -> bool {
        matches!(
            method,
            TASKS_SEND_SUBSCRIBE | MESSAGE_STREAM | TASKS_RESUBSCRIBE
        )
    }
}

/// JSON-RPC 2.0 request correlation identifier (`string`, `integer`, or `null`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JsonRpcId {
    /// String correlation identifier.
    Str(String),
    /// Signed 64-bit integer correlation identifier.
    Num(i64),
    /// Explicit JSON `null` identifier (e.g., parse error responses).
    Null,
}

impl From<String> for JsonRpcId {
    fn from(s: String) -> Self {
        Self::Str(s)
    }
}

impl From<&str> for JsonRpcId {
    fn from(s: &str) -> Self {
        Self::Str(s.to_owned())
    }
}

impl From<i64> for JsonRpcId {
    fn from(n: i64) -> Self {
        Self::Num(n)
    }
}

/// Generic JSON-RPC 2.0 request envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    /// Protocol version string (must be `"2.0"`).
    pub jsonrpc: String,
    /// Optional request identifier (`None` denotes a JSON-RPC notification).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<JsonRpcId>,
    /// Target RPC method name.
    pub method: String,
    /// Structured method parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl JsonRpcRequest {
    /// Constructs a new typed JSON-RPC 2.0 request with serialized `params`.
    pub fn new<P: Serialize>(
        id: impl Into<JsonRpcId>,
        method: impl Into<String>,
        params: &P,
    ) -> A2aResult<Self> {
        Ok(Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: Some(id.into()),
            method: method.into(),
            params: Some(serde_json::to_value(params)?),
        })
    }

    /// Validates that `jsonrpc == "2.0"` and `method` is non-empty.
    pub fn validate_envelope(&self) -> A2aResult<()> {
        if self.jsonrpc != JSONRPC_VERSION {
            return Err(A2aError::InvalidRequest(format!(
                "unsupported jsonrpc version `{}`, expected `2.0`",
                self.jsonrpc
            )));
        }
        if self.method.trim().is_empty() {
            return Err(A2aError::InvalidRequest(
                "JSON-RPC `method` must not be empty".to_owned(),
            ));
        }
        Ok(())
    }

    /// Deserializes `params` into the strongly-typed parameter struct `P`.
    pub fn parse_params<P: DeserializeOwned>(&self) -> A2aResult<P> {
        let raw = self
            .params
            .clone()
            .unwrap_or_else(|| Value::Object(Map::new()));
        serde_json::from_value(raw).map_err(|err| {
            A2aError::InvalidParams(format!(
                "invalid parameters for method `{}`: {err}",
                self.method
            ))
        })
    }
}

/// Generic JSON-RPC 2.0 response envelope containing either `result` or `error`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    /// Protocol version string (`"2.0"`).
    pub jsonrpc: String,
    /// Echoed request correlation identifier.
    pub id: JsonRpcId,
    /// Successful result payload (mutually exclusive with `error`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Failure payload (mutually exclusive with `result`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcErrorObject>,
}

impl JsonRpcResponse {
    /// Creates a successful JSON-RPC 2.0 response wrapping a serializable `result`.
    pub fn success<T: Serialize>(id: JsonRpcId, result: &T) -> A2aResult<Self> {
        Ok(Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            result: Some(serde_json::to_value(result)?),
            error: None,
        })
    }

    /// Creates an error JSON-RPC 2.0 response from an [`A2aError`].
    pub fn from_error(id: JsonRpcId, err: &A2aError) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            result: None,
            error: Some(err.to_rpc_error()),
        }
    }

    /// Extracts and deserializes `result` into `T`, or converts `error` into [`A2aError`].
    pub fn into_result<T: DeserializeOwned>(self) -> A2aResult<T> {
        if let Some(err_obj) = self.error {
            return Err(A2aError::from_rpc_error(err_obj));
        }
        let val = self.result.ok_or_else(|| {
            A2aError::InvalidAgentResponse(
                "JSON-RPC response missing both `result` and `error`".to_owned(),
            )
        })?;
        serde_json::from_value(val).map_err(|err| {
            A2aError::InvalidAgentResponse(format!(
                "failed to deserialize JSON-RPC `result` payload: {err}"
            ))
        })
    }
}

/// Optional per-request execution configuration inside [`TaskSendParams`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageSendConfiguration {
    /// Output MIME types accepted by the caller (e.g., `["text/plain", "application/json"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accepted_output_modes: Vec<String>,
    /// Maximum number of recent history turns to return in the resulting [`Task`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_length: Option<usize>,
    /// Inline push notification webhook configuration bound at task creation time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub push_notification_config: Option<PushNotificationConfig>,
    /// If `true` (default for unary `tasks/send`), wait until the task reaches a terminal or
    /// interrupted (`input-required`) state before returning.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocking: Option<bool>,
}

/// Parameters for `tasks/send`, `message/send`, `tasks/sendSubscribe`, and `message/stream`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskSendParams {
    /// Optional caller-supplied task ID (also read from `message.task_id` if omitted).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Optional context/session ID (also read from `message.context_id` if omitted).
    #[serde(alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub context_id: Option<String>,
    /// Inbound user message payload.
    pub message: Message,
    /// Optional execution & negotiation configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configuration: Option<MessageSendConfiguration>,
    /// Legacy top-level `historyLength` field accepted for v0.1 compatibility.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_length: Option<usize>,
    /// Legacy top-level `pushNotification` field accepted for v0.1 compatibility.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub push_notification: Option<PushNotificationConfig>,
    /// Optional target skill ID hint for multi-skill agents.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_id: Option<String>,
    /// Optional caller metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
}

impl TaskSendParams {
    /// Creates simple [`TaskSendParams`] wrapping a [`Message`].
    pub fn new(message: Message) -> Self {
        Self {
            id: message.task_id.clone(),
            context_id: message.context_id.clone(),
            message,
            configuration: None,
            history_length: None,
            push_notification: None,
            skill_id: None,
            metadata: None,
        }
    }

    /// Resolves the effective task ID from either `params.id` or `params.message.task_id`.
    pub fn effective_task_id(&self) -> Option<&str> {
        self.id
            .as_deref()
            .or(self.message.task_id.as_deref())
            .filter(|s| !s.trim().is_empty())
    }

    /// Resolves the effective context ID from either `params.context_id` or `params.message.context_id`.
    pub fn effective_context_id(&self) -> Option<&str> {
        self.context_id
            .as_deref()
            .or(self.message.context_id.as_deref())
            .filter(|s| !s.trim().is_empty())
    }

    /// Resolves the effective `history_length` cap across v0.2 `configuration` and v0.1 top-level fields.
    pub fn effective_history_length(&self) -> Option<usize> {
        self.configuration
            .as_ref()
            .and_then(|c| c.history_length)
            .or(self.history_length)
    }

    /// Resolves any inline [`PushNotificationConfig`] attached to the send request.
    pub fn effective_push_config(&self) -> Option<&PushNotificationConfig> {
        self.configuration
            .as_ref()
            .and_then(|c| c.push_notification_config.as_ref())
            .or(self.push_notification.as_ref())
    }

    /// Resolves accepted output MIME types if provided by the client.
    pub fn accepted_output_modes(&self) -> &[String] {
        self.configuration
            .as_ref()
            .map_or(&[], |c| c.accepted_output_modes.as_slice())
    }
}

/// Parameters for `tasks/get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskQueryParams {
    /// Target task identifier.
    pub id: String,
    /// Optional cap on the number of trailing history messages returned.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_length: Option<usize>,
    /// Optional request metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
}

/// Parameters for `tasks/cancel`, `tasks/resubscribe`, and `tasks/pushNotification/get|delete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskIdParams {
    /// Target task identifier.
    pub id: String,
    /// Optional cancellation reason or request metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
}

/// Streaming status transition event emitted over SSE (`tasks/sendSubscribe`) and push webhooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskStatusUpdateEvent {
    /// Task identifier.
    pub task_id: String,
    /// Context / session identifier.
    pub context_id: String,
    /// Updated task status.
    pub status: TaskStatus,
    /// `true` when this event concludes the current SSE stream (terminal or interrupted state).
    #[serde(rename = "final")]
    pub is_final: bool,
    /// Optional event metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
}

/// Streaming artifact delta event emitted over SSE (`tasks/sendSubscribe`) and push webhooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskArtifactUpdateEvent {
    /// Task identifier.
    pub task_id: String,
    /// Context / session identifier.
    pub context_id: String,
    /// Full artifact or incremental chunk (`append` + `last_chunk`).
    pub artifact: Artifact,
    /// Optional event metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
}

/// Discriminated union of events carried inside `result` of an A2A SSE JSON-RPC frame or webhook.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum A2aStreamEvent {
    /// Task lifecycle state transition (`kind = "status-update"`).
    #[serde(rename = "status-update")]
    StatusUpdate(TaskStatusUpdateEvent),
    /// Task artifact creation or streaming chunk (`kind = "artifact-update"`).
    #[serde(rename = "artifact-update")]
    ArtifactUpdate(TaskArtifactUpdateEvent),
    /// Complete task snapshot (`kind = "task"`).
    #[serde(rename = "task")]
    TaskSnapshot(Task),
}

impl A2aStreamEvent {
    /// Returns the owning `task_id` across all stream event variants.
    pub fn task_id(&self) -> &str {
        match self {
            Self::StatusUpdate(ev) => &ev.task_id,
            Self::ArtifactUpdate(ev) => &ev.task_id,
            Self::TaskSnapshot(task) => &task.id,
        }
    }

    /// Returns `true` if this event terminates an active SSE subscription.
    pub fn is_stream_final(&self) -> bool {
        match self {
            Self::StatusUpdate(ev) => ev.is_final || ev.status.state.is_terminal(),
            Self::ArtifactUpdate(_) => false,
            Self::TaskSnapshot(task) => {
                task.status.state.is_terminal() || task.status.state.is_interrupted()
            }
        }
    }
}

/// Re-export convenience alias for `tasks/pushNotification/set` parameter / result payloads.
pub type PushNotificationSetParams = TaskPushNotificationConfig;
