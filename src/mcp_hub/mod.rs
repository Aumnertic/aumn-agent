//! Track 09 — Full MCP 2025/2026 Server Host, Multi-Server Connection
//! Multiplexer, Dynamic Tool Search Router, Safe CodeAct Pipeline DSL, and
//! SemVer Plugin Registry (`src/mcp_hub/`).

#![forbid(unsafe_code)]

pub mod codeact;
pub mod protocol;
pub mod registry;
pub mod router;
pub mod server;

use std::sync::Arc;

use thiserror::Error;

pub use self::protocol::{
    ClientCapabilities, ContentAnnotations, ContentBlock, CursorCodec, EmbeddedResourceBody,
    ImplementationInfo, InboundWireFrame, InitializeParams, InitializeResult, JsonRpcError,
    JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, McpProtocolVersion, ParsedWirePayload,
    ProgressToken, RequestId, RequestMeta, Role, RpcErrorCode, ServerCapabilities,
    parse_wire_payload,
};
pub use self::server::{
    McpServerHost, McpServerHostConfig, McpServerSession, SessionLifecyclePhase,
};

/// Unified error type across the `mcp_hub` subsystem.
#[derive(Debug, Error)]
pub enum McpHubError {
    #[error("MCP JSON-RPC protocol error ({code}): {message}")]
    Protocol { code: i32, message: String },

    #[error("transport I/O failure: {0}")]
    TransportIo(#[from] std::io::Error),

    #[error("JSON serialization failure: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("configuration error: {0}")]
    Configuration(String),
}

impl From<JsonRpcError> for McpHubError {
    fn from(err: JsonRpcError) -> Self {
        Self::Protocol {
            code: err.code,
            message: err.message,
        }
    }
}

/// Convenience result alias for `mcp_hub` operations.
pub type HubResult<T> = Result<T, McpHubError>;

/// High-level facade coordinating the Aumn-Agent MCP Server Host.
#[derive(Clone, Debug, Default)]
pub struct McpHub {
    host: Arc<McpServerHost>,
}

impl McpHub {
    pub fn new(cfg: McpServerHostConfig) -> Self {
        Self {
            host: Arc::new(McpServerHost::new(cfg, None)),
        }
    }

    pub fn from_host(host: Arc<McpServerHost>) -> Self {
        Self { host }
    }

    pub fn server_host(&self) -> &Arc<McpServerHost> {
        &self.host
    }
}
