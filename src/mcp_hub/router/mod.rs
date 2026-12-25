//! Multi-Server MCP Connection Multiplexer: resilient upstream connection
//! supervisor pool, circuit-breaker health monitor, content-addressed SHA-256
//! schema cache, and 64-character collision-free LLM namespace aliasing.

pub mod health_monitor;
pub mod namespace;
pub mod schema_cache;
pub mod upstream_pool;

pub use self::health_monitor::{
    CircuitBreakerStatus, HealthPolicyConfig, LatencyWindow, ServerHealthSnapshot,
    UpstreamHealthMonitor,
};
pub use self::namespace::{
    AliasedToolRoute, MAX_LLM_TOOL_NAME_LEN, NamespaceRebuildReport, NamespaceResolver,
    NamespaceStrategy, ToolRouteCandidate, fit_llm_identifier_limit, sanitize_identifier_segment,
};
pub use self::schema_cache::{
    CachedToolEntry, SchemaRefreshDelta, UpstreamSchemaCache, canonicalize_json,
    compact_json_schema, estimate_text_tokens, estimate_tool_tokens,
};
pub use self::upstream_pool::{
    DecorrelatedBackoff, HttpJsonRpcUpstreamClient, LoopbackHostUpstreamClient,
    UpstreamConnectionState, UpstreamEndpointClient, UpstreamServerSpec, UpstreamSlotSnapshot,
    UpstreamSupervisorPool, UpstreamTransportSpec,
};
