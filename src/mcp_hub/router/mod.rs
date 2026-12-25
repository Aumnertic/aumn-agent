//! Multi-Server MCP Connection Multiplexer & Claude-Code-Style Dynamic
//! `tool_search` Deferred-Loading Router (`src/mcp_hub/router/`).

pub mod bm25_index;
pub mod deferred_loader;
pub mod health_monitor;
pub mod multiplexer;
pub mod namespace;
pub mod schema_cache;
pub mod semantic_scorer;
pub mod tokenizer;
pub mod upstream_pool;

pub use self::bm25_index::{Bm25Parameters, Bm25SearchHit, Bm25ToolIndex, ToolIndexDocument};
pub use self::deferred_loader::{
    ActiveTurnToolSet, DeferredLoadingConfig, DeferredToolController, META_TOOL_CALL,
    META_TOOL_DESCRIBE, META_TOOL_SEARCH, ToolSearchCard, meta_tool_call_spec,
    meta_tool_describe_spec, meta_tool_search_spec,
};
pub use self::health_monitor::{
    CircuitBreakerStatus, HealthPolicyConfig, LatencyWindow, ServerHealthSnapshot,
    UpstreamHealthMonitor,
};
pub use self::multiplexer::{McpMultiplexerRouter, MultiplexerSyncReport};
pub use self::namespace::{
    AliasedToolRoute, MAX_LLM_TOOL_NAME_LEN, NamespaceRebuildReport, NamespaceResolver,
    NamespaceStrategy, ToolRouteCandidate, fit_llm_identifier_limit, sanitize_identifier_segment,
};
pub use self::schema_cache::{
    CachedToolEntry, SchemaRefreshDelta, UpstreamSchemaCache, canonicalize_json,
    compact_json_schema, estimate_text_tokens, estimate_tool_tokens,
};
pub use self::semantic_scorer::{
    DenseEmbedding, EMBEDDING_DIM, HybridToolMatch, SemanticHybridRanker, embed_weighted_features,
};
pub use self::tokenizer::{
    FieldZone, ParsedToolQuery, ToolQueryAnalyzer, char_trigrams, split_identifier_and_text,
    stem_token,
};
pub use self::upstream_pool::{
    DecorrelatedBackoff, HttpJsonRpcUpstreamClient, LoopbackHostUpstreamClient,
    UpstreamConnectionState, UpstreamEndpointClient, UpstreamServerSpec, UpstreamSlotSnapshot,
    UpstreamSupervisorPool, UpstreamTransportSpec,
};
