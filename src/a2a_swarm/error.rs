//! Error taxonomy, JSON-RPC 2.0 error codes, and Google A2A protocol error mapping.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// Standard JSON-RPC 2.0 and Google Agent2Agent (A2A) protocol error codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct A2aErrorCode(pub i32);

impl A2aErrorCode {
    /// Invalid JSON was received by the server (`-32700`).
    pub const PARSE_ERROR: Self = Self(-32700);
    /// The JSON sent is not a valid Request object (`-32600`).
    pub const INVALID_REQUEST: Self = Self(-32600);
    /// The method does not exist or is not available (`-32601`).
    pub const METHOD_NOT_FOUND: Self = Self(-32601);
    /// Invalid method parameter(s) (`-32602`).
    pub const INVALID_PARAMS: Self = Self(-32602);
    /// Internal JSON-RPC error (`-32603`).
    pub const INTERNAL_ERROR: Self = Self(-32603);

    /// Referenced task ID does not exist (`-32001`).
    pub const TASK_NOT_FOUND: Self = Self(-32001);
    /// Task is in a terminal state or otherwise cannot be canceled (`-32002`).
    pub const TASK_NOT_CANCELABLE: Self = Self(-32002);
    /// Agent does not advertise or enable push notifications (`-32003`).
    pub const PUSH_NOTIFICATION_NOT_SUPPORTED: Self = Self(-32003);
    /// Requested A2A operation or capability is not supported (`-32004`).
    pub const UNSUPPORTED_OPERATION: Self = Self(-32004);
    /// Input or output MIME mode is incompatible with agent capabilities (`-32005`).
    pub const CONTENT_TYPE_NOT_SUPPORTED: Self = Self(-32005);
    /// Remote agent returned an invalid or malformed A2A payload (`-32006`).
    pub const INVALID_AGENT_RESPONSE: Self = Self(-32006);
    /// Request lacked required authentication credentials (`-32007`).
    pub const AUTHENTICATION_REQUIRED: Self = Self(-32007);
    /// Authenticated principal lacks required scope or permission (`-32008`).
    pub const AUTHORIZATION_DENIED: Self = Self(-32008);
    /// Rate limit or quota exceeded on the target agent (`-32009`).
    pub const RATE_LIMIT_EXCEEDED: Self = Self(-32009);
    /// Illegal task state transition attempted (`-32010`).
    pub const INVALID_STATE_TRANSITION: Self = Self(-32010);
    /// Webhook signature or replay check failed (`-32011`).
    pub const WEBHOOK_VERIFICATION_FAILED: Self = Self(-32011);
    /// Streaming capability is not enabled on the agent (`-32012`).
    pub const STREAMING_NOT_SUPPORTED: Self = Self(-32012);
    /// Swarm orchestration or consensus runtime error (`-32020`).
    pub const ORCHESTRATION_ERROR: Self = Self(-32020);
    /// Governance quota or cycle-breaker tripped (`-32021`).
    pub const GOVERNANCE_VIOLATION: Self = Self(-32021);

    /// Raw integer value of the JSON-RPC error code.
    pub const fn as_i32(self) -> i32 {
        self.0
    }

    /// Canonical short name for structured telemetry and diagnostics.
    pub const fn canonical_name(self) -> &'static str {
        match self.0 {
            -32700 => "parse_error",
            -32600 => "invalid_request",
            -32601 => "method_not_found",
            -32602 => "invalid_params",
            -32603 => "internal_error",
            -32001 => "task_not_found",
            -32002 => "task_not_cancelable",
            -32003 => "push_notification_not_supported",
            -32004 => "unsupported_operation",
            -32005 => "content_type_not_supported",
            -32006 => "invalid_agent_response",
            -32007 => "authentication_required",
            -32008 => "authorization_denied",
            -32009 => "rate_limit_exceeded",
            -32010 => "invalid_state_transition",
            -32011 => "webhook_verification_failed",
            -32012 => "streaming_not_supported",
            -32020 => "orchestration_error",
            -32021 => "governance_violation",
            _ => "server_error",
        }
    }

    /// Maps a protocol error code to a sensible HTTP status code when HTTP-level
    /// rejection is appropriate (e.g., auth challenges or malformed framing).
    pub const fn http_status(self) -> u16 {
        match self.0 {
            -32700 | -32600 | -32602 => 400,
            -32007 => 401,
            -32008 => 403,
            -32601 | -32001 => 404,
            -32002 | -32010 => 409,
            -32005 => 415,
            -32009 => 429,
            -32003 | -32004 | -32012 => 501,
            -32006 => 502,
            _ => 500,
        }
    }

    /// Returns true if an automatic client retry with backoff is safe and meaningful.
    pub const fn is_retryable(self) -> bool {
        matches!(self.0, -32603 | -32006 | -32009)
    }
}

impl fmt::Display for A2aErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.canonical_name(), self.0)
    }
}

/// Wire-format JSON-RPC 2.0 `error` object returned inside an A2A response envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcErrorObject {
    /// Numeric JSON-RPC / A2A error code.
    pub code: i32,
    /// Human-readable short error summary.
    pub message: String,
    /// Optional structured diagnostic payload.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl JsonRpcErrorObject {
    /// Constructs a new wire error object without auxiliary data.
    pub fn new(code: A2aErrorCode, message: impl Into<String>) -> Self {
        Self {
            code: code.as_i32(),
            message: message.into(),
            data: None,
        }
    }

    /// Constructs a new wire error object with structured diagnostic data.
    pub fn with_data(code: A2aErrorCode, message: impl Into<String>, data: Value) -> Self {
        Self {
            code: code.as_i32(),
            message: message.into(),
            data: Some(data),
        }
    }

    /// Strongly-typed wrapper around the raw integer code.
    pub const fn error_code(&self) -> A2aErrorCode {
        A2aErrorCode(self.code)
    }
}

impl fmt::Display for JsonRpcErrorObject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.error_code(), self.message)
    }
}

/// Unified result alias across the `a2a_swarm` subsystem.
pub type A2aResult<T> = Result<T, A2aError>;

/// Comprehensive error type for Google A2A protocol, swarm topologies, consensus, and governance.
#[derive(Debug, Error)]
pub enum A2aError {
    /// Malformed JSON payload or framing syntax failure.
    #[error("JSON parse error: {0}")]
    ParseError(String),

    /// Structurally invalid JSON-RPC 2.0 request envelope.
    #[error("invalid JSON-RPC request: {0}")]
    InvalidRequest(String),

    /// Unknown JSON-RPC method name.
    #[error("method not found: {method}")]
    MethodNotFound {
        /// Unrecognized RPC method string.
        method: String,
    },

    /// Invalid or missing RPC method parameters.
    #[error("invalid parameters: {0}")]
    InvalidParams(String),

    /// Referenced task ID was not found in the task store.
    #[error("task not found: {task_id}")]
    TaskNotFound {
        /// Identifier of the missing task.
        task_id: String,
    },

    /// Attempted to cancel a task that has already reached a terminal state.
    #[error("task `{task_id}` cannot be canceled in state `{state}`")]
    TaskNotCancelable {
        /// Identifier of the task.
        task_id: String,
        /// Current state string of the task.
        state: String,
    },

    /// Attempted an illegal transition in the A2A `TaskState` finite state machine.
    #[error("illegal task state transition for `{task_id}`: `{from}` -> `{to}`")]
    InvalidStateTransition {
        /// Identifier of the task.
        task_id: String,
        /// Origin state.
        from: String,
        /// Requested destination state.
        to: String,
    },

    /// Push notification operations invoked against an agent without push support.
    #[error("push notifications are not supported: {0}")]
    PushNotificationNotSupported(String),

    /// SSE streaming operations invoked against an agent without streaming support.
    #[error("SSE streaming is not supported: {0}")]
    StreamingNotSupported(String),

    /// Generic unsupported capability or operation.
    #[error("unsupported A2A operation: {0}")]
    UnsupportedOperation(String),

    /// Incompatible input or output MIME content type.
    #[error("content type `{mime_type}` is not supported")]
    ContentTypeNotSupported {
        /// Rejected MIME type string.
        mime_type: String,
    },

    /// Invalid `AgentCard` metadata or schema validation failure.
    #[error("invalid agent card: {0}")]
    InvalidAgentCard(String),

    /// Missing or invalid authentication credentials.
    #[error("authentication required: {0}")]
    AuthenticationRequired(String),

    /// Insufficient scopes or permissions for an authenticated caller.
    #[error("authorization denied: {0}")]
    AuthorizationDenied(String),

    /// Rate limit or concurrency quota tripped.
    #[error("rate limit exceeded: {reason} (retry_after_ms={retry_after_ms:?})")]
    RateLimitExceeded {
        /// Explanation of which limiter tripped.
        reason: String,
        /// Optional client backoff hint in milliseconds.
        retry_after_ms: Option<u64>,
    },

    /// Webhook HMAC signature mismatch, expired timestamp, or replay detected.
    #[error("webhook verification failed: {0}")]
    WebhookVerificationFailed(String),

    /// Remote agent returned a JSON-RPC error object.
    #[error("remote JSON-RPC error {0}")]
    RemoteRpc(JsonRpcErrorObject),

    /// Remote agent returned malformed HTTP, SSE, or schema-violating data.
    #[error("invalid response from remote agent: {0}")]
    InvalidAgentResponse(String),

    /// Network, TCP, or HTTP transport failure.
    #[error("transport error: {0}")]
    Transport(String),

    /// SQLite or persistent store error.
    #[error("persistence store error: {0}")]
    Storage(String),

    /// Multi-agent orchestration topology failure (handoff guard, SLA default, etc.).
    #[error("orchestration topology error: {0}")]
    Orchestration(String),

    /// Consensus, debate, or voting failure.
    #[error("consensus engine error: {0}")]
    Consensus(String),

    /// Governance quota exhaustion, cycle detection, or CRDT invariant error.
    #[error("swarm governance violation: {0}")]
    Governance(String),

    /// Unexpected internal runtime failure.
    #[error("internal error: {0}")]
    Internal(String),
}

impl A2aError {
    /// Maps this error variant to its canonical `A2aErrorCode`.
    pub fn code(&self) -> A2aErrorCode {
        match self {
            Self::ParseError(_) => A2aErrorCode::PARSE_ERROR,
            Self::InvalidRequest(_) => A2aErrorCode::INVALID_REQUEST,
            Self::MethodNotFound { .. } => A2aErrorCode::METHOD_NOT_FOUND,
            Self::InvalidParams(_) | Self::InvalidAgentCard(_) => A2aErrorCode::INVALID_PARAMS,
            Self::TaskNotFound { .. } => A2aErrorCode::TASK_NOT_FOUND,
            Self::TaskNotCancelable { .. } => A2aErrorCode::TASK_NOT_CANCELABLE,
            Self::InvalidStateTransition { .. } => A2aErrorCode::INVALID_STATE_TRANSITION,
            Self::PushNotificationNotSupported(_) => A2aErrorCode::PUSH_NOTIFICATION_NOT_SUPPORTED,
            Self::StreamingNotSupported(_) => A2aErrorCode::STREAMING_NOT_SUPPORTED,
            Self::UnsupportedOperation(_) => A2aErrorCode::UNSUPPORTED_OPERATION,
            Self::ContentTypeNotSupported { .. } => A2aErrorCode::CONTENT_TYPE_NOT_SUPPORTED,
            Self::AuthenticationRequired(_) => A2aErrorCode::AUTHENTICATION_REQUIRED,
            Self::AuthorizationDenied(_) => A2aErrorCode::AUTHORIZATION_DENIED,
            Self::RateLimitExceeded { .. } => A2aErrorCode::RATE_LIMIT_EXCEEDED,
            Self::WebhookVerificationFailed(_) => A2aErrorCode::WEBHOOK_VERIFICATION_FAILED,
            Self::RemoteRpc(obj) => obj.error_code(),
            Self::InvalidAgentResponse(_) => A2aErrorCode::INVALID_AGENT_RESPONSE,
            Self::Orchestration(_) | Self::Consensus(_) => A2aErrorCode::ORCHESTRATION_ERROR,
            Self::Governance(_) => A2aErrorCode::GOVERNANCE_VIOLATION,
            Self::Transport(_) | Self::Storage(_) | Self::Internal(_) => {
                A2aErrorCode::INTERNAL_ERROR
            }
        }
    }

    /// Converts this error into a serializable `JsonRpcErrorObject`, attaching structured
    /// context fields when available.
    pub fn to_rpc_error(&self) -> JsonRpcErrorObject {
        match self {
            Self::RemoteRpc(existing) => existing.clone(),
            Self::TaskNotFound { task_id } => JsonRpcErrorObject::with_data(
                self.code(),
                self.to_string(),
                serde_json::json!({ "taskId": task_id }),
            ),
            Self::TaskNotCancelable { task_id, state } => JsonRpcErrorObject::with_data(
                self.code(),
                self.to_string(),
                serde_json::json!({ "taskId": task_id, "state": state }),
            ),
            Self::InvalidStateTransition { task_id, from, to } => JsonRpcErrorObject::with_data(
                self.code(),
                self.to_string(),
                serde_json::json!({ "taskId": task_id, "from": from, "to": to }),
            ),
            Self::ContentTypeNotSupported { mime_type } => JsonRpcErrorObject::with_data(
                self.code(),
                self.to_string(),
                serde_json::json!({ "mimeType": mime_type }),
            ),
            Self::RateLimitExceeded {
                reason,
                retry_after_ms,
            } => JsonRpcErrorObject::with_data(
                self.code(),
                self.to_string(),
                serde_json::json!({
                    "reason": reason,
                    "retryAfterMs": retry_after_ms,
                }),
            ),
            _ => JsonRpcErrorObject::new(self.code(), self.to_string()),
        }
    }

    /// Reconstructs an `A2aError` from a wire `JsonRpcErrorObject` returned by a peer agent.
    pub fn from_rpc_error(err: JsonRpcErrorObject) -> Self {
        let data_str = |key: &str| -> Option<String> {
            err.data
                .as_ref()
                .and_then(|v| v.get(key))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        };

        match A2aErrorCode(err.code) {
            A2aErrorCode::PARSE_ERROR => Self::ParseError(err.message),
            A2aErrorCode::INVALID_REQUEST => Self::InvalidRequest(err.message),
            A2aErrorCode::METHOD_NOT_FOUND => Self::MethodNotFound {
                method: data_str("method").unwrap_or(err.message),
            },
            A2aErrorCode::INVALID_PARAMS => Self::InvalidParams(err.message),
            A2aErrorCode::TASK_NOT_FOUND => Self::TaskNotFound {
                task_id: data_str("taskId").unwrap_or(err.message),
            },
            A2aErrorCode::TASK_NOT_CANCELABLE => Self::TaskNotCancelable {
                task_id: data_str("taskId").unwrap_or_else(|| "unknown".to_owned()),
                state: data_str("state").unwrap_or_else(|| "terminal".to_owned()),
            },
            A2aErrorCode::PUSH_NOTIFICATION_NOT_SUPPORTED => {
                Self::PushNotificationNotSupported(err.message)
            }
            A2aErrorCode::STREAMING_NOT_SUPPORTED => Self::StreamingNotSupported(err.message),
            A2aErrorCode::UNSUPPORTED_OPERATION => Self::UnsupportedOperation(err.message),
            A2aErrorCode::CONTENT_TYPE_NOT_SUPPORTED => Self::ContentTypeNotSupported {
                mime_type: data_str("mimeType").unwrap_or(err.message),
            },
            A2aErrorCode::AUTHENTICATION_REQUIRED => Self::AuthenticationRequired(err.message),
            A2aErrorCode::AUTHORIZATION_DENIED => Self::AuthorizationDenied(err.message),
            A2aErrorCode::RATE_LIMIT_EXCEEDED => {
                let retry_after_ms = err
                    .data
                    .as_ref()
                    .and_then(|v| v.get("retryAfterMs"))
                    .and_then(Value::as_u64);
                Self::RateLimitExceeded {
                    reason: data_str("reason").unwrap_or(err.message),
                    retry_after_ms,
                }
            }
            _ => Self::RemoteRpc(err),
        }
    }

    /// Returns true if retrying the operation may succeed without changing parameters.
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Transport(_)) || self.code().is_retryable()
    }
}

impl From<std::io::Error> for A2aError {
    fn from(err: std::io::Error) -> Self {
        Self::Transport(err.to_string())
    }
}

impl From<serde_json::Error> for A2aError {
    fn from(err: serde_json::Error) -> Self {
        Self::ParseError(err.to_string())
    }
}

impl From<reqwest::Error> for A2aError {
    fn from(err: reqwest::Error) -> Self {
        Self::Transport(err.to_string())
    }
}

impl From<rusqlite::Error> for A2aError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Storage(err.to_string())
    }
}

/// Returns current UNIX epoch timestamp in milliseconds using `std::time::SystemTime`.
pub fn epoch_ms_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Formats an RFC 3339 UTC timestamp using `jiff::Timestamp`.
pub fn iso8601_now() -> String {
    jiff::Timestamp::now().to_string()
}
