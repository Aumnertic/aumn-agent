//! Core JSON-RPC 2.0 and Model Context Protocol (2024-11-05 through 2026-01-15)
//! wire structures, capability negotiation types, content blocks, and signed
//! pagination cursors.

use std::collections::BTreeMap;
use std::fmt;

use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// Required JSON-RPC version tag for all MCP wire envelopes.
pub const JSONRPC_VERSION: &str = "2.0";

/// Returns the current UTC epoch timestamp in milliseconds.
pub fn now_epoch_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

/// Returns the current UTC timestamp formatted as RFC 3339.
pub fn now_rfc3339() -> String {
    jiff::Timestamp::now().to_string()
}

/// JSON-RPC 2.0 request identifier. Per the MCP specification, request IDs MUST
/// be strings or integers and MUST NOT be null.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    String(String),
    Number(i64),
}

impl RequestId {
    pub fn as_key(&self) -> String {
        match self {
            Self::String(s) => format!("s:{s}"),
            Self::Number(n) => format!("n:{n}"),
        }
    }
}

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::String(s) => f.write_str(s),
            Self::Number(n) => write!(f, "{n}"),
        }
    }
}

impl From<&str> for RequestId {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl From<String> for RequestId {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<i64> for RequestId {
    fn from(value: i64) -> Self {
        Self::Number(value)
    }
}

/// Opaque token supplied inside `params._meta.progressToken` to correlate
/// out-of-band `notifications/progress` updates with an in-flight request.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ProgressToken {
    String(String),
    Number(i64),
}

impl fmt::Display for ProgressToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::String(s) => f.write_str(s),
            Self::Number(n) => write!(f, "{n}"),
        }
    }
}

/// Standard JSON-RPC 2.0 and MCP protocol error codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcErrorCode {
    ParseError,
    InvalidRequest,
    MethodNotFound,
    InvalidParams,
    InternalError,
    RequestTimeout,
    ResourceNotFound,
    UrlElicitationRequired,
    SessionNotInitialized,
    SessionNotFound,
    CapabilityUnsupported,
    RateLimited,
    RequestCancelled,
}

impl RpcErrorCode {
    pub const fn code(self) -> i32 {
        match self {
            Self::ParseError => -32700,
            Self::InvalidRequest => -32600,
            Self::MethodNotFound => -32601,
            Self::InvalidParams => -32602,
            Self::InternalError => -32603,
            Self::RequestTimeout => -32001,
            Self::ResourceNotFound => -32002,
            Self::UrlElicitationRequired => -32003,
            Self::SessionNotInitialized => -32004,
            Self::SessionNotFound => -32005,
            Self::CapabilityUnsupported => -32006,
            Self::RateLimited => -32029,
            Self::RequestCancelled => -32800,
        }
    }
}

/// Structured JSON-RPC 2.0 error object returned inside failed responses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl JsonRpcError {
    pub fn new(code: RpcErrorCode, message: impl Into<String>) -> Self {
        Self {
            code: code.code(),
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    pub fn parse_error(detail: impl Into<String>) -> Self {
        Self::new(RpcErrorCode::ParseError, detail)
    }

    pub fn invalid_request(detail: impl Into<String>) -> Self {
        Self::new(RpcErrorCode::InvalidRequest, detail)
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::new(
            RpcErrorCode::MethodNotFound,
            format!("method not found: {method}"),
        )
    }

    pub fn invalid_params(detail: impl Into<String>) -> Self {
        Self::new(RpcErrorCode::InvalidParams, detail)
    }

    pub fn internal_error(detail: impl Into<String>) -> Self {
        Self::new(RpcErrorCode::InternalError, detail)
    }

    pub fn resource_not_found(uri: &str) -> Self {
        Self::new(
            RpcErrorCode::ResourceNotFound,
            format!("resource not found: {uri}"),
        )
        .with_data(json!({ "uri": uri }))
    }

    pub fn session_not_initialized() -> Self {
        Self::new(
            RpcErrorCode::SessionNotInitialized,
            "server session has not completed `initialize` handshake",
        )
    }

    pub fn capability_unsupported(capability: &str) -> Self {
        Self::new(
            RpcErrorCode::CapabilityUnsupported,
            format!("capability is not supported or enabled: {capability}"),
        )
    }

    pub fn cancelled(reason: impl Into<String>) -> Self {
        Self::new(RpcErrorCode::RequestCancelled, reason)
    }

    pub fn timeout(detail: impl Into<String>) -> Self {
        Self::new(RpcErrorCode::RequestTimeout, detail)
    }

    pub fn rate_limited(detail: impl Into<String>) -> Self {
        Self::new(RpcErrorCode::RateLimited, detail)
    }
}

impl fmt::Display for JsonRpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "JSON-RPC error {}: {}", self.code, self.message)
    }
}

impl std::error::Error for JsonRpcError {}

/// Optional `_meta` block attached to MCP request or notification parameters.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_token: Option<ProgressToken>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// JSON-RPC 2.0 request envelope expecting a matching response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub id: RequestId,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl JsonRpcRequest {
    pub fn new(id: impl Into<RequestId>, method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: id.into(),
            method: method.into(),
            params,
        }
    }

    /// Extracts `_meta.progressToken` from request params if present.
    pub fn progress_token(&self) -> Option<ProgressToken> {
        let meta = self.params.as_ref()?.get("_meta")?;
        let token_val = meta.get("progressToken")?;
        serde_json::from_value(token_val.clone()).ok()
    }
}

/// JSON-RPC 2.0 notification envelope (no `id`, never expects a response).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcNotification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl JsonRpcNotification {
    pub fn new(method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            method: method.into(),
            params,
        }
    }
}

/// JSON-RPC 2.0 response envelope carrying either `result` or `error`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Option<RequestId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

impl JsonRpcResponse {
    pub fn success(id: RequestId, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: Some(id),
            result: Some(result),
            error: None,
        }
    }

    pub fn failure(id: Option<RequestId>, error: JsonRpcError) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            result: None,
            error: Some(error),
        }
    }

    pub fn is_error(&self) -> bool {
        self.error.is_some()
    }
}

/// Classified single JSON-RPC 2.0 envelope decoded from a wire payload.
#[derive(Debug, Clone, PartialEq)]
pub enum InboundWireFrame {
    Request(JsonRpcRequest),
    Notification(JsonRpcNotification),
    Response(JsonRpcResponse),
    Invalid {
        id: Option<RequestId>,
        error: JsonRpcError,
    },
}

/// Decoded wire payload representing either a single JSON-RPC object or a
/// non-empty JSON-RPC 2.0 batch array.
#[derive(Debug, Clone, PartialEq)]
pub enum ParsedWirePayload {
    Single(InboundWireFrame),
    Batch(Vec<InboundWireFrame>),
}

/// Parses and validates raw JSON-RPC 2.0 text into requests, notifications,
/// responses, or per-item invalid-request diagnostics.
pub fn parse_wire_payload(raw: &str) -> Result<ParsedWirePayload, JsonRpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(JsonRpcError::parse_error("empty JSON-RPC payload"));
    }
    let root: Value = serde_json::from_str(trimmed)
        .map_err(|err| JsonRpcError::parse_error(format!("malformed JSON: {err}")))?;

    match root {
        Value::Object(map) => Ok(ParsedWirePayload::Single(classify_json_object(map))),
        Value::Array(items) => {
            if items.is_empty() {
                return Err(JsonRpcError::invalid_request(
                    "JSON-RPC batch array must not be empty",
                ));
            }
            let mut frames = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::Object(map) => frames.push(classify_json_object(map)),
                    _ => frames.push(InboundWireFrame::Invalid {
                        id: None,
                        error: JsonRpcError::invalid_request(
                            "batch element must be a JSON object",
                        ),
                    }),
                }
            }
            Ok(ParsedWirePayload::Batch(frames))
        }
        _ => Err(JsonRpcError::invalid_request(
            "JSON-RPC payload must be an object or array",
        )),
    }
}

fn classify_json_object(mut map: serde_json::Map<String, Value>) -> InboundWireFrame {
    let extracted_id = match map.get("id") {
        Some(Value::String(s)) if !s.is_empty() => Some(RequestId::String(s.clone())),
        Some(Value::Number(n)) => n.as_i64().map(RequestId::Number),
        _ => None,
    };

    let version_ok = map
        .get("jsonrpc")
        .and_then(Value::as_str)
        .is_some_and(|v| v == JSONRPC_VERSION);
    if !version_ok {
        return InboundWireFrame::Invalid {
            id: extracted_id,
            error: JsonRpcError::invalid_request("missing or unsupported `jsonrpc` version"),
        };
    }

    let has_method = map.contains_key("method");
    let has_id = map.contains_key("id");
    let has_result = map.contains_key("result");
    let has_error = map.contains_key("error");

    if has_method {
        let Some(method) = map
            .remove("method")
            .and_then(|v| v.as_str().map(str::to_owned))
        else {
            return InboundWireFrame::Invalid {
                id: extracted_id,
                error: JsonRpcError::invalid_request("`method` must be a string"),
            };
        };
        if method.trim().is_empty() {
            return InboundWireFrame::Invalid {
                id: extracted_id,
                error: JsonRpcError::invalid_request("`method` must not be empty"),
            };
        }
        let params = map.remove("params");
        if let Some(p) = &params
            && !p.is_object()
            && !p.is_array()
            && !p.is_null()
        {
            return InboundWireFrame::Invalid {
                id: extracted_id,
                error: JsonRpcError::invalid_request("`params` must be an object or array"),
            };
        }
        let normalized_params = params.filter(|p| !p.is_null());

        if has_id {
            let Some(id) = extracted_id else {
                return InboundWireFrame::Invalid {
                    id: None,
                    error: JsonRpcError::invalid_request(
                        "MCP request `id` must be a non-empty string or integer (not null)",
                    ),
                };
            };
            InboundWireFrame::Request(JsonRpcRequest::new(id, method, normalized_params))
        } else {
            InboundWireFrame::Notification(JsonRpcNotification::new(method, normalized_params))
        }
    } else if has_result || has_error {
        if has_result && has_error {
            return InboundWireFrame::Invalid {
                id: extracted_id,
                error: JsonRpcError::invalid_request(
                    "response cannot contain both `result` and `error`",
                ),
            };
        }
        let error = if let Some(err_val) = map.remove("error") {
            match serde_json::from_value::<JsonRpcError>(err_val) {
                Ok(parsed) => Some(parsed),
                Err(err) => {
                    return InboundWireFrame::Invalid {
                        id: extracted_id,
                        error: JsonRpcError::invalid_request(format!(
                            "malformed response `error` object: {err}"
                        )),
                    };
                }
            }
        } else {
            None
        };
        InboundWireFrame::Response(JsonRpcResponse {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: extracted_id,
            result: map.remove("result"),
            error,
        })
    } else {
        InboundWireFrame::Invalid {
            id: extracted_id,
            error: JsonRpcError::invalid_request(
                "JSON-RPC envelope must specify `method`, `result`, or `error`",
            ),
        }
    }
}

/// Supported MCP specification revisions from 2024-11-05 through 2026-01-15.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum McpProtocolVersion {
    #[serde(rename = "2024-11-05")]
    V2024_11_05,
    #[serde(rename = "2025-03-26")]
    V2025_03_26,
    #[serde(rename = "2025-06-18")]
    V2025_06_18,
    #[serde(rename = "2026-01-15")]
    V2026_01_15,
}

impl McpProtocolVersion {
    pub const LATEST: Self = Self::V2026_01_15;

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V2024_11_05 => "2024-11-05",
            Self::V2025_03_26 => "2025-03-26",
            Self::V2025_06_18 => "2025-06-18",
            Self::V2026_01_15 => "2026-01-15",
        }
    }

    /// Negotiates protocol version per MCP lifecycle rules: if the client's
    /// requested version is known, echo it; otherwise respond with our latest
    /// supported version so the client can accept or disconnect cleanly.
    pub fn negotiate(requested: &str) -> Self {
        match requested.trim() {
            "2024-11-05" => Self::V2024_11_05,
            "2025-03-26" => Self::V2025_03_26,
            "2025-06-18" => Self::V2025_06_18,
            "2026-01-15" => Self::V2026_01_15,
            _ => Self::LATEST,
        }
    }

    pub const fn supports_audio_content(self) -> bool {
        matches!(
            self,
            Self::V2025_03_26 | Self::V2025_06_18 | Self::V2026_01_15
        )
    }

    pub const fn supports_structured_tool_output(self) -> bool {
        matches!(self, Self::V2025_06_18 | Self::V2026_01_15)
    }

    pub const fn supports_streamable_http(self) -> bool {
        matches!(
            self,
            Self::V2025_03_26 | Self::V2025_06_18 | Self::V2026_01_15
        )
    }
}

/// Client or server implementation metadata exchanged during `initialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImplementationInfo {
    pub name: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RootsClientCapability {
    #[serde(default)]
    pub list_changed: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SamplingClientCapability {}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElicitationClientCapability {}

/// Capabilities advertised by a connecting MCP client.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClientCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roots: Option<RootsClientCapability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling: Option<SamplingClientCapability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elicitation: Option<ElicitationClientCapability>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub experimental: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolsServerCapability {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_changed: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourcesServerCapability {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscribe: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_changed: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptsServerCapability {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_changed: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoggingServerCapability {}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionsServerCapability {}

/// Capabilities advertised by the Aumn-Agent MCP Server Host.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ServerCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<ToolsServerCapability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourcesServerCapability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompts: Option<PromptsServerCapability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logging: Option<LoggingServerCapability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completions: Option<CompletionsServerCapability>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub experimental: BTreeMap<String, Value>,
}

impl ServerCapabilities {
    pub fn full_mcp_2026() -> Self {
        Self {
            tools: Some(ToolsServerCapability {
                list_changed: Some(true),
            }),
            resources: Some(ResourcesServerCapability {
                subscribe: Some(true),
                list_changed: Some(true),
            }),
            prompts: Some(PromptsServerCapability {
                list_changed: Some(true),
            }),
            logging: Some(LoggingServerCapability {}),
            completions: Some(CompletionsServerCapability {}),
            experimental: BTreeMap::new(),
        }
    }
}

/// Parameters sent by client on `initialize`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    pub protocol_version: String,
    #[serde(default)]
    pub capabilities: ClientCapabilities,
    pub client_info: ImplementationInfo,
}

/// Result returned by server on `initialize`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    pub protocol_version: String,
    pub capabilities: ServerCapabilities,
    pub server_info: ImplementationInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

/// Speaker role for prompts, sampling messages, and content annotations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

/// Optional audience and priority metadata attached to MCP content blocks.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentAnnotations {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audience: Vec<Role>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
}

/// Embedded resource body inside a `ContentBlock::Resource`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EmbeddedResourceBody {
    Text {
        uri: String,
        #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        text: String,
    },
    Blob {
        uri: String,
        #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        blob: String,
    },
}

/// Polymorphic MCP content block returned by tools, prompts, and sampling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        annotations: Option<ContentAnnotations>,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        annotations: Option<ContentAnnotations>,
    },
    Audio {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        annotations: Option<ContentAnnotations>,
    },
    Resource {
        resource: EmbeddedResourceBody,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        annotations: Option<ContentAnnotations>,
    },
    #[serde(rename = "resource_link")]
    ResourceLink {
        uri: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        annotations: Option<ContentAnnotations>,
    },
}

impl ContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            annotations: None,
        }
    }

    pub fn image_base64(data: impl Into<String>, mime_type: impl Into<String>) -> Self {
        Self::Image {
            data: data.into(),
            mime_type: mime_type.into(),
            annotations: None,
        }
    }

    pub fn resource_text(
        uri: impl Into<String>,
        mime_type: Option<String>,
        text: impl Into<String>,
    ) -> Self {
        Self::Resource {
            resource: EmbeddedResourceBody::Text {
                uri: uri.into(),
                mime_type,
                text: text.into(),
            },
            annotations: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CursorPayload {
    scope: String,
    offset: usize,
    generation: u64,
}

/// HMAC-SHA256 authenticated pagination cursor codec preventing cursor forgery
/// or cross-endpoint reuse (`tools/list` cursor rejected on `resources/list`).
#[derive(Debug, Clone)]
pub struct CursorCodec {
    secret: Vec<u8>,
}

impl CursorCodec {
    pub fn new(secret: impl Into<Vec<u8>>) -> Self {
        let mut bytes = secret.into();
        if bytes.is_empty() {
            bytes.extend_from_slice(b"aumn-mcp-hub-default-cursor-key");
        }
        Self { secret: bytes }
    }

    pub fn encode(&self, scope: &str, offset: usize, generation: u64) -> String {
        let payload = CursorPayload {
            scope: scope.to_owned(),
            offset,
            generation,
        };
        let json_bytes = serde_json::to_vec(&payload).unwrap_or_default();
        let sig = self.sign(&json_bytes);
        let encoded_payload = BASE64_URL_SAFE_NO_PAD.encode(&json_bytes);
        let encoded_sig = BASE64_URL_SAFE_NO_PAD.encode(&sig[..16]);
        format!("{encoded_payload}.{encoded_sig}")
    }

    pub fn decode(&self, raw: &str, expected_scope: &str) -> Result<(usize, u64), JsonRpcError> {
        let Some((b64_payload, b64_sig)) = raw.split_once('.') else {
            return Err(JsonRpcError::invalid_params("malformed pagination cursor"));
        };
        let payload_bytes = BASE64_URL_SAFE_NO_PAD
            .decode(b64_payload)
            .map_err(|_| JsonRpcError::invalid_params("invalid cursor base64 payload"))?;
        let provided_sig = BASE64_URL_SAFE_NO_PAD
            .decode(b64_sig)
            .map_err(|_| JsonRpcError::invalid_params("invalid cursor signature encoding"))?;
        let expected_sig = self.sign(&payload_bytes);
        if provided_sig.len() != 16 || provided_sig.as_slice() != &expected_sig[..16] {
            return Err(JsonRpcError::invalid_params(
                "pagination cursor signature verification failed",
            ));
        }
        let parsed: CursorPayload = serde_json::from_slice(&payload_bytes)
            .map_err(|_| JsonRpcError::invalid_params("corrupted pagination cursor structure"))?;
        if parsed.scope != expected_scope {
            return Err(JsonRpcError::invalid_params(format!(
                "pagination cursor scope mismatch: expected `{expected_scope}`"
            )));
        }
        Ok((parsed.offset, parsed.generation))
    }

    fn sign(&self, data: &[u8]) -> [u8; 32] {
        let mut mac =
            HmacSha256::new_from_slice(&self.secret).expect("HMAC-SHA256 accepts any key length");
        mac.update(data);
        let result = mac.finalize().into_bytes();
        let mut out = [0u8; 32];
        out.copy_from_slice(&result);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_parser_distinguishes_request_notification_response_and_null_id() {
        let req_raw = r#"{"jsonrpc":"2.0","id":42,"method":"tools/list","params":{"cursor":"abc"}}"#;
        match parse_wire_payload(req_raw).unwrap() {
            ParsedWirePayload::Single(InboundWireFrame::Request(req)) => {
                assert_eq!(req.id, RequestId::Number(42));
                assert_eq!(req.method, "tools/list");
            }
            other => panic!("unexpected frame: {other:?}"),
        }

        let notif_raw = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        assert!(matches!(
            parse_wire_payload(notif_raw).unwrap(),
            ParsedWirePayload::Single(InboundWireFrame::Notification(_))
        ));

        let null_id_raw = r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#;
        assert!(matches!(
            parse_wire_payload(null_id_raw).unwrap(),
            ParsedWirePayload::Single(InboundWireFrame::Invalid { .. })
        ));
    }

    #[test]
    fn signed_cursor_roundtrip_and_tamper_rejection() {
        let codec = CursorCodec::new(b"unit-test-secret".to_vec());
        let cursor = codec.encode("tools/list", 50, 3);
        assert_eq!(codec.decode(&cursor, "tools/list").unwrap(), (50, 3));
        assert!(codec.decode(&cursor, "resources/list").is_err());

        let mut tampered = cursor.clone();
        tampered.push('A');
        assert!(codec.decode(&tampered, "tools/list").is_err());
    }
}
