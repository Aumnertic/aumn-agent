//! MCP 2025/2026 Server catalogs, RFC-6570 URI templates, conditional prompt
//! templates, completion ranker, cancellation/progress registry, and
//! bidirectional `sampling/createMessage` broker.

pub mod progress_cancel;
pub mod prompts_completion;
pub mod resources_provider;
pub mod sampling_broker;
pub mod tools_provider;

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
pub use self::tools_provider::{
    CallToolParams, CallToolResult, ClosureToolHandler, ListToolsParams, ListToolsResult,
    McpToolHandler, McpToolSpec, ToolBehaviorAnnotations, ToolExecutionContext, ToolsCatalog,
    validate_json_against_schema,
};
