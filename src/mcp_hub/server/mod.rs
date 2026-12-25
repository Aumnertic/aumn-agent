//! Full MCP 2025/2026 Server Host, JSON-RPC 2.0 session lifecycle dispatcher,
//! async stdio NDJSON/Content-Length transport, and Streamable HTTP + SSE
//! transport.

pub mod host;
pub mod http_sse_transport;
pub mod progress_cancel;
pub mod prompts_completion;
pub mod resources_provider;
pub mod sampling_broker;
pub mod stdio_transport;
pub mod tools_provider;

pub use self::host::{
    McpServerHost, McpServerHostConfig, McpServerSession, SessionLifecyclePhase,
};
pub use self::http_sse_transport::{
    HttpSseTransportConfig, RunningHttpSseServer, start_http_sse_server,
};
pub use self::progress_cancel::{
    CancelledNotificationParams, InFlightGuard, InFlightRegistry, InFlightSnapshot, LoggingLevel,
    LoggingMessageParams, OutboundPacketSink, ProgressNotificationParams, ProgressSender,
    ServerOutboundPacket, SessionStructuredLogger, SetLevelParams,
};
pub use self::prompts_completion::{
    CompleteParams, CompleteResult, CompletionArgument, CompletionContext, CompletionOutcome,
    CompletionReference, GetPromptParams, GetPromptResult, ListPromptsParams, ListPromptsResult,
    PromptArgument, PromptDescriptor, PromptMessage, PromptMessageTemplate,
    PromptsAndCompletionCatalog, RegisteredPrompt,
};
pub use self::resources_provider::{
    ListResourceTemplatesResult, ListResourcesParams, ListResourcesResult, McpResourceHandler,
    ReadResourceParams, ReadResourceResult, ResourceContentItem, ResourceDescriptor,
    ResourceTemplateDescriptor, ResourceUpdatedNotificationParams, ResourcesCatalog,
    SubscribeResourceParams, SubscriptionManager, UnsubscribeResourceParams, UriTemplate,
};
pub use self::sampling_broker::{
    ClientRequestBroker, CreateMessageParams, CreateMessageResult, IncludeContext, ListRootsResult,
    LocalFallbackSampler, ModelHint, ModelPreferences, RootEntry, SamplingHandle, SamplingMessage,
    SamplingSafetyPolicy,
};
pub use self::stdio_transport::{
    StdioTransportConfig, WireFramingMode, read_wire_frame, serve_async_io, serve_process_stdio,
    write_wire_frame,
};
pub use self::tools_provider::{
    CallToolParams, CallToolResult, ClosureToolHandler, ListToolsParams, ListToolsResult,
    McpToolHandler, McpToolSpec, ToolBehaviorAnnotations, ToolExecutionContext, ToolsCatalog,
    validate_json_against_schema,
};
