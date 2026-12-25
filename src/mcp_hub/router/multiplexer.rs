//! Top-Level Multi-Server MCP Multiplexer & Dynamic `tool_search` Router.
//! Coordinates upstream supervisor discovery, SHA-256 schema caching, 64-char
//! collision-free aliasing, BM25F + 256-dim dense hybrid tool indexing across
//! 500+ tools, active-turn deferred schema injection, and fault-tolerant routing.

use std::sync::{Arc, RwLock as StdRwLock};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::mcp_hub::protocol::JsonRpcError;
use crate::mcp_hub::router::bm25_index::{Bm25ToolIndex, ToolIndexDocument};
use crate::mcp_hub::router::deferred_loader::{
    ActiveTurnToolSet, DeferredLoadingConfig, DeferredToolController, META_TOOL_CALL,
    META_TOOL_DESCRIBE, META_TOOL_SEARCH, ToolSearchCard,
};
use crate::mcp_hub::router::health_monitor::{HealthPolicyConfig, UpstreamHealthMonitor};
use crate::mcp_hub::router::namespace::{
    NamespaceRebuildReport, NamespaceResolver, ToolRouteCandidate,
};
use crate::mcp_hub::router::schema_cache::{CachedToolEntry, UpstreamSchemaCache};
use crate::mcp_hub::router::semantic_scorer::SemanticHybridRanker;
use crate::mcp_hub::router::upstream_pool::{
    UpstreamEndpointClient, UpstreamServerSpec, UpstreamSupervisorPool,
};
use crate::mcp_hub::server::McpServerHost;
use crate::mcp_hub::server::tools_provider::{CallToolResult, McpToolSpec};

/// Summary returned after synchronizing schemas and search indices across all
/// upstream MCP servers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiplexerSyncReport {
    pub healthy_servers: usize,
    pub failed_servers: Vec<String>,
    pub drifted_servers: Vec<String>,
    pub total_indexed_tools: usize,
    pub namespace_report: NamespaceRebuildReport,
}

#[derive(Debug, Default)]
struct SearchEngines {
    bm25: Bm25ToolIndex,
    semantic: SemanticHybridRanker,
}

/// Unified Multi-Server MCP Connection Multiplexer & Dynamic Tool Search Router.
#[derive(Clone, Debug)]
pub struct McpMultiplexerRouter {
    pool: UpstreamSupervisorPool,
    health: UpstreamHealthMonitor,
    cache: UpstreamSchemaCache,
    namespace: NamespaceResolver,
    deferred: DeferredToolController,
    indices: Arc<StdRwLock<SearchEngines>>,
}

impl Default for McpMultiplexerRouter {
    fn default() -> Self {
        Self::new(
            None,
            HealthPolicyConfig::default(),
            DeferredLoadingConfig::default(),
        )
    }
}

impl McpMultiplexerRouter {
    pub fn new(
        loopback_host: Option<Arc<McpServerHost>>,
        health_cfg: HealthPolicyConfig,
        deferred_cfg: DeferredLoadingConfig,
    ) -> Self {
        Self {
            pool: UpstreamSupervisorPool::new(loopback_host),
            health: UpstreamHealthMonitor::new(health_cfg),
            cache: UpstreamSchemaCache::default(),
            namespace: NamespaceResolver::default(),
            deferred: DeferredToolController::new(deferred_cfg),
            indices: Arc::new(StdRwLock::new(SearchEngines::default())),
        }
    }

    pub fn pool(&self) -> &UpstreamSupervisorPool {
        &self.pool
    }

    pub fn health(&self) -> &UpstreamHealthMonitor {
        &self.health
    }

    pub fn schema_cache(&self) -> &UpstreamSchemaCache {
        &self.cache
    }

    pub fn namespace(&self) -> &NamespaceResolver {
        &self.namespace
    }

    pub fn deferred_controller(&self) -> &DeferredToolController {
        &self.deferred
    }

    pub fn indexed_tool_count(&self) -> usize {
        self.indices
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .bm25
            .len()
    }

    pub fn register_upstream(
        &self,
        spec: UpstreamServerSpec,
        custom_client: Option<Arc<dyn UpstreamEndpointClient>>,
    ) -> Result<(), JsonRpcError> {
        self.pool.register_server(spec, custom_client)
    }

    /// Synchronizes tool schemas across all registered upstream servers in
    /// parallel, retaining cached cold-start schemas for temporarily unreachable
    /// servers while rebuilding collision-free aliases and search postings.
    pub async fn sync_all_upstreams(&self) -> MultiplexerSyncReport {
        let discovered = self.pool.discover_all_tools().await;
        let mut report = MultiplexerSyncReport::default();

        for (server_id, outcome) in discovered {
            match outcome {
                Ok(specs) => {
                    report.healthy_servers += 1;
                    self.health.record_success(&server_id, 5);
                    let delta = self.cache.upsert_server_tools(&server_id, &specs);
                    if self
                        .health
                        .observe_schema_digest(&server_id, &delta.server_catalog_sha256)
                    {
                        report.drifted_servers.push(server_id);
                    }
                }
                Err(err) => {
                    self.health.record_failure(&server_id, err.message);
                    report.failed_servers.push(server_id);
                }
            }
        }

        let ns_report = self.rebuild_namespace_and_search_indices(& BTreeMapPriority::FromPool(
            &self.pool,
        ));
        report.total_indexed_tools = ns_report.total_routes;
        report.namespace_report = ns_report;
        report
    }

    /// Offline/snapshot bulk indexer allowing 500+ pre-cached or synthetic
    /// upstream tool schemas to be indexed immediately without live sockets.
    pub fn ingest_cached_server_catalog(
        &self,
        server_id: &str,
        priority: i32,
        specs: &[McpToolSpec],
    ) -> NamespaceRebuildReport {
        let delta = self.cache.upsert_server_tools(server_id, specs);
        self.health
            .observe_schema_digest(server_id, &delta.server_catalog_sha256);
        self.rebuild_namespace_and_search_indices(&BTreeMapPriority::Override {
            pool: &self.pool,
            extra_server: server_id,
            extra_priority: priority,
        })
    }

    /// Searches across all indexed tools using hybrid BM25F + 256-dim dense
    /// semantic RRF + MMR ranking, supporting `select:a,b`, `+mandatory`,
    /// `-exclude`, `server:id`, and `mode:readonly`.
    pub fn search_tools(
        &self,
        session_id: Option<&str>,
        raw_query: &str,
        max_results: Option<usize>,
    ) -> Vec<ToolSearchCard> {
        let limit = max_results
            .unwrap_or(self.deferred.config().default_search_top_k)
            .clamp(1, self.deferred.config().max_search_top_k);

        let guard = self.indices.read().unwrap_or_else(|p| p.into_inner());
        let parsed = guard.bm25.analyzer().parse_query(raw_query);

        let mut cards = Vec::new();
        let mut seen = std::collections::BTreeSet::new();

        // 1. Honor explicit `select:alias_a,alias_b` directives first:
        for direct in &parsed.direct_select_aliases {
            if let Ok(route) = self.namespace.resolve(direct)
                && seen.insert(route.public_alias.clone())
                && let Some(entry) = self.cache.get_tool(&route.server_id, &route.raw_tool_name)
            {
                cards.push(build_search_card(&route.public_alias, &entry, 1.0));
            }
        }
        if parsed.is_direct_select_only() || cards.len() >= limit {
            cards.truncate(limit);
            return cards;
        }

        // 2. Hybrid BM25F + Dense Semantic RRF + Co-occurrence + MMR search:
        let remaining = limit.saturating_sub(cards.len());
        let bm25_hits = guard.bm25.search(&parsed, remaining * 5);
        let hybrid_hits =
            guard
                .semantic
                .rank_hybrid(&parsed, &bm25_hits, session_id, remaining + cards.len());

        for hit in hybrid_hits {
            if cards.len() >= limit {
                break;
            }
            if !seen.insert(hit.public_alias.clone()) {
                continue;
            }
            if let Ok(route) = self.namespace.resolve(&hit.public_alias)
                && let Some(entry) = self.cache.get_tool(&route.server_id, &route.raw_tool_name)
            {
                cards.push(build_search_card(
                    &route.public_alias,
                    &entry,
                    hit.fused_score,
                ));
            }
        }
        cards
    }

    /// Compiles the active-turn LLM tool list for `session_id`, optionally
    /// pre-warming top matches for `user_turn_query` alongside the session's
    /// unlocked working set, pinned tools, and `tool_search` meta-tools.
    pub fn compile_turn_tools(
        &self,
        session_id: &str,
        user_turn_query: Option<&str>,
    ) -> ActiveTurnToolSet {
        let prewarmed: Vec<String> = match user_turn_query.map(str::trim) {
            Some(q) if !q.is_empty() => self
                .search_tools(Some(session_id), q, Some(4))
                .into_iter()
                .map(|c| c.alias)
                .collect(),
            _ => Vec::new(),
        };
        self.deferred
            .compile_turn_tools(session_id, &self.cache, &self.namespace, &prewarmed)
    }

    /// Dispatches either a deferred-loading meta-tool (`tool_search`,
    /// `tool_describe`, `tool_call`) or a routed upstream MCP tool call.
    pub async fn invoke_tool(
        &self,
        session_id: &str,
        tool_name: &str,
        arguments: Map<String, Value>,
    ) -> Result<CallToolResult, JsonRpcError> {
        match tool_name {
            META_TOOL_SEARCH => self.handle_meta_search(session_id, &arguments),
            META_TOOL_DESCRIBE => self.handle_meta_describe(&arguments),
            META_TOOL_CALL => Box::pin(self.handle_meta_call(session_id, arguments)).await,
            alias => self.call_routed_upstream(session_id, alias, arguments).await,
        }
    }

    fn handle_meta_search(
        &self,
        session_id: &str,
        arguments: &Map<String, Value>,
    ) -> Result<CallToolResult, JsonRpcError> {
        let query = arguments
            .get("query")
            .and_then(Value::as_str)
            .ok_or_else(|| JsonRpcError::invalid_params("`tool_search` requires string `query`"))?;
        let max_results = arguments
            .get("max_results")
            .and_then(Value::as_u64)
            .map(|n| n as usize);

        let cards = self.search_tools(Some(session_id), query, max_results);
        let unlocked_aliases: Vec<String> = cards.iter().map(|c| c.alias.clone()).collect();
        let newly_added = self
            .deferred
            .unlock_tools_for_session(session_id, &unlocked_aliases);

        Ok(CallToolResult::structured(json!({
            "query": query,
            "matches_count": cards.len(),
            "newly_unlocked": newly_added,
            "tools": cards,
        })))
    }

    fn handle_meta_describe(
        &self,
        arguments: &Map<String, Value>,
    ) -> Result<CallToolResult, JsonRpcError> {
        let name = arguments
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| JsonRpcError::invalid_params("`tool_describe` requires `name`"))?;
        let route = self.namespace.resolve(name)?;
        let entry = self
            .cache
            .get_tool(&route.server_id, &route.raw_tool_name)
            .ok_or_else(|| {
                JsonRpcError::invalid_params(format!("schema missing for `{}`", route.public_alias))
            })?;
        self.deferred
            .unlock_tools_for_session("ephemeral", std::slice::from_ref(&route.public_alias));

        Ok(CallToolResult::structured(json!({
            "alias": route.public_alias,
            "server_id": route.server_id,
            "raw_tool_name": route.raw_tool_name,
            "description": entry.description,
            "inputSchema": entry.full_input_schema,
            "outputSchema": entry.output_schema,
            "annotations": entry.annotations,
            "schema_sha256": entry.schema_sha256,
        })))
    }

    async fn handle_meta_call(
        &self,
        session_id: &str,
        mut arguments: Map<String, Value>,
    ) -> Result<CallToolResult, JsonRpcError> {
        let target = arguments
            .remove("name")
            .and_then(|v| v.as_str().map(str::to_owned))
            .ok_or_else(|| JsonRpcError::invalid_params("`tool_call` requires `name`"))?;
        if matches!(
            target.as_str(),
            META_TOOL_SEARCH | META_TOOL_DESCRIBE | META_TOOL_CALL
        ) {
            return Err(JsonRpcError::invalid_params(
                "`tool_call` cannot recursively invoke meta-tools",
            ));
        }
        let nested_args = arguments
            .remove("arguments")
            .and_then(|v| match v {
                Value::Object(m) => Some(m),
                _ => None,
            })
            .unwrap_or_default();
        self.call_routed_upstream(session_id, &target, nested_args)
            .await
    }

    async fn call_routed_upstream(
        &self,
        session_id: &str,
        alias_or_qualified: &str,
        arguments: Map<String, Value>,
    ) -> Result<CallToolResult, JsonRpcError> {
        let route = self.namespace.resolve(alias_or_qualified)?;
        self.health.admit_call(&route.server_id)?;

        let started = Instant::now();
        let outcome = self
            .pool
            .call_upstream_tool(&route.server_id, &route.raw_tool_name, arguments)
            .await;
        let elapsed_ms = started.elapsed().as_millis() as u64;

        match outcome {
            Ok(result) => {
                self.health.record_success(&route.server_id, elapsed_ms);
                self.deferred
                    .record_tool_invoked(session_id, &route.public_alias);
                self.indices
                    .write()
                    .unwrap_or_else(|p| p.into_inner())
                    .semantic
                    .record_tool_usage(session_id, &route.public_alias);
                Ok(result)
            }
            Err(err) => {
                if err.code != -32602 {
                    self.health
                        .record_failure(&route.server_id, err.message.clone());
                }
                Err(err)
            }
        }
    }

    fn rebuild_namespace_and_search_indices(
        &self,
        priorities: &BTreeMapPriority<'_>,
    ) -> NamespaceRebuildReport {
        let all_cached = self.cache.all_entries();
        let candidates: Vec<ToolRouteCandidate> = all_cached
            .iter()
            .map(|e| ToolRouteCandidate {
                server_id: e.server_id.clone(),
                raw_tool_name: e.raw_tool_name.clone(),
                server_priority: priorities.priority_of(&e.server_id),
            })
            .collect();

        let ns_report = self.namespace.rebuild(candidates);
        let mut guard = self.indices.write().unwrap_or_else(|p| p.into_inner());
        let mut fresh_bm25 = Bm25ToolIndex::default();
        // Preserve learned co-occurrence transitions while refreshing vectors:
        let mut fresh_semantic = guard.semantic.clone();

        for entry in &all_cached {
            let Some(alias) = self
                .namespace
                .alias_for(&entry.server_id, &entry.raw_tool_name)
            else {
                continue;
            };
            let is_ro = entry
                .annotations
                .as_ref()
                .and_then(|a| a.read_only_hint)
                .unwrap_or(false);
            let doc = ToolIndexDocument::from_schema(
                alias,
                &entry.server_id,
                &entry.raw_tool_name,
                &entry.description,
                &entry.full_input_schema,
                is_ro,
                entry.full_schema_tokens,
            );
            fresh_semantic.upsert_document(&doc, fresh_bm25.analyzer());
            fresh_bm25.upsert_document(doc);
        }

        guard.bm25 = fresh_bm25;
        guard.semantic = fresh_semantic;
        ns_report
    }
}

enum BTreeMapPriority<'a> {
    FromPool(&'a UpstreamSupervisorPool),
    Override {
        pool: &'a UpstreamSupervisorPool,
        extra_server: &'a str,
        extra_priority: i32,
    },
}

impl BTreeMapPriority<'_> {
    fn priority_of(&self, server_id: &str) -> i32 {
        match self {
            Self::FromPool(pool) => pool.server_priority(server_id).unwrap_or(50),
            Self::Override {
                pool,
                extra_server,
                extra_priority,
            } => {
                if server_id == *extra_server {
                    *extra_priority
                } else {
                    pool.server_priority(server_id).unwrap_or(50)
                }
            }
        }
    }
}

fn build_search_card(alias: &str, entry: &CachedToolEntry, score: f64) -> ToolSearchCard {
    let required_set: std::collections::BTreeSet<&str> = entry
        .full_input_schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let mut required_params = Vec::new();
    let mut optional_params = Vec::new();
    if let Some(props) = entry
        .full_input_schema
        .get("properties")
        .and_then(Value::as_object)
    {
        for k in props.keys() {
            if required_set.contains(k.as_str()) {
                required_params.push(k.clone());
            } else {
                optional_params.push(k.clone());
            }
        }
    }

    let read_only = entry
        .annotations
        .as_ref()
        .and_then(|a| a.read_only_hint)
        .unwrap_or(false);

    ToolSearchCard {
        alias: alias.to_owned(),
        server_id: entry.server_id.clone(),
        description: entry.description.clone(),
        required_params,
        optional_params,
        read_only,
        relevance_score: (score * 10_000.0).round() / 10_000.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_hub::server::tools_provider::ToolBehaviorAnnotations;

    #[tokio::test]
    async fn indexes_540_tools_and_cuts_active_turn_tokens_by_over_90_percent() {
        let router = McpMultiplexerRouter::default();
        let domains = [
            ("github", "pull request issue commit branch review"),
            ("kubernetes", "cluster pod deployment service ingress"),
            ("postgres", "database sql table index query transaction"),
            ("calendar", "schedule meeting event reminder attendee"),
            ("mail_hub", "inbox email thread attachment sender"),
            ("slack", "channel message reaction thread mention"),
            ("jira", "sprint ticket epic backlog assignee"),
            ("filesystem", "file directory symlink permissions archive"),
            ("prometheus", "metric alert histogram query dashboard"),
        ];

        for (idx, (srv, vocab)) in domains.iter().enumerate() {
            let mut specs = Vec::with_capacity(60);
            for n in 0..60 {
                specs.push(McpToolSpec {
                    name: format!("{srv}_action_{n}"),
                    title: None,
                    description: Some(format!("Performs {vocab} operation #{n} on {srv}")),
                    input_schema: json!({
                        "type": "object",
                        "required": ["target_id"],
                        "properties": {
                            "target_id": { "type": "string", "description": "Primary identifier" },
                            "filter": { "type": "string", "description": vocab },
                            "limit": { "type": "integer" }
                        }
                    }),
                    output_schema: None,
                    annotations: Some(ToolBehaviorAnnotations::read_only("op")),
                });
            }
            router.ingest_cached_server_catalog(srv, (100 - idx as i32) * 10, &specs);
        }

        assert_eq!(router.indexed_tool_count(), 540);

        // Execute meta `tool_search` for Kubernetes pod deployment:
        let mut search_args = Map::new();
        search_args.insert("query".into(), Value::String("+k8s deploy pods".into()));
        search_args.insert("max_results".into(), json!(5));
        let res = router
            .invoke_tool("turn-sess", META_TOOL_SEARCH, search_args)
            .await
            .unwrap();
        let structured = res.structured_content.unwrap();
        assert_eq!(structured["matches_count"], 5);

        let turn_set = router.compile_turn_tools("turn-sess", None);
        assert!(turn_set.deferred_mode_active);
        assert_eq!(turn_set.injected_tool_count, 8); // 3 meta-tools + 5 unlocked k8s tools
        assert!(turn_set.token_savings_ratio > 0.90);
    }
}
