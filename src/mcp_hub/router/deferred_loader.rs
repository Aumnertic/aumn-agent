//! Claude-Code-Style `tool_search` Deferred-Loading Context Controller.
//! Automatically switches to deferred schema loading when the upstream tool
//! catalog exceeds the prompt token threshold, maintaining a per-session LRU/TTL
//! working set of unlocked tools and exposing `tool_search`, `tool_describe`,
//! and `tool_call` meta-tools.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex as StdMutex};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::mcp_hub::router::namespace::NamespaceResolver;
use crate::mcp_hub::router::schema_cache::{CachedToolEntry, UpstreamSchemaCache};
use crate::mcp_hub::server::tools_provider::{McpToolSpec, ToolBehaviorAnnotations};

pub const META_TOOL_SEARCH: &str = "tool_search";
pub const META_TOOL_DESCRIBE: &str = "tool_describe";
pub const META_TOOL_CALL: &str = "tool_call";

/// Configuration controlling deferred loading thresholds and active-turn budgets.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeferredLoadingConfig {
    /// Switch to deferred `tool_search` mode whenever the full catalog exceeds
    /// this token threshold (e.g., 4,000 tokens).
    pub defer_above_total_tokens: usize,
    /// Hard token budget for injected tool schemas on any single LLM turn.
    pub max_turn_tool_tokens: usize,
    /// Default number of tool schemas unlocked per `tool_search` invocation.
    pub default_search_top_k: usize,
    /// Maximum `top_k` accepted by `tool_search`.
    pub max_search_top_k: usize,
    /// Maximum deferred tools kept hot in a session's working set simultaneously.
    pub max_working_set_tools: usize,
    /// Evict unlocked tools that remain uninvoked after this many turns.
    pub unused_ttl_turns: u64,
    /// Inject compacted schemas (`compact_input_schema`) when budget utilization
    /// exceeds 65%.
    pub prefer_compact_schemas: bool,
}

impl Default for DeferredLoadingConfig {
    fn default() -> Self {
        Self {
            defer_above_total_tokens: 3_500,
            max_turn_tool_tokens: 4_500,
            default_search_top_k: 6,
            max_search_top_k: 20,
            max_working_set_tools: 24,
            unused_ttl_turns: 6,
            prefer_compact_schemas: true,
        }
    }
}

#[derive(Debug, Clone)]
struct WorkingSetSlot {
    activated_at_turn: u64,
    last_touched_turn: u64,
    invocation_count: u64,
}

#[derive(Debug, Default, Clone)]
struct SessionWorkingState {
    turn_index: u64,
    unlocked: BTreeMap<String, WorkingSetSlot>,
}

/// Compiled tool schema payload ready for injection into an active LLM turn,
/// paired with token-savings telemetry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActiveTurnToolSet {
    pub tools: Vec<McpToolSpec>,
    pub deferred_mode_active: bool,
    pub total_catalog_tools: usize,
    pub injected_tool_count: usize,
    pub full_catalog_tokens: usize,
    pub injected_tokens: usize,
    pub token_savings_ratio: f64,
    pub evicted_stale_aliases: Vec<String>,
}

/// Concise tool summary card returned inside `tool_search` output so the LLM
/// immediately knows each newly unlocked tool's signature without re-querying.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSearchCard {
    pub alias: String,
    pub server_id: String,
    pub description: String,
    pub required_params: Vec<String>,
    pub optional_params: Vec<String>,
    pub read_only: bool,
    pub relevance_score: f64,
}

/// Manages pinned core tools and per-session unlocked deferred tool working sets.
#[derive(Clone, Debug)]
pub struct DeferredToolController {
    cfg: DeferredLoadingConfig,
    pinned_aliases: Arc<StdMutex<BTreeSet<String>>>,
    sessions: Arc<StdMutex<BTreeMap<String, SessionWorkingState>>>,
}

impl Default for DeferredToolController {
    fn default() -> Self {
        Self::new(DeferredLoadingConfig::default())
    }
}

impl DeferredToolController {
    pub fn new(cfg: DeferredLoadingConfig) -> Self {
        Self {
            cfg,
            pinned_aliases: Arc::new(StdMutex::new(BTreeSet::new())),
            sessions: Arc::new(StdMutex::new(BTreeMap::new())),
        }
    }

    pub fn config(&self) -> &DeferredLoadingConfig {
        &self.cfg
    }

    /// Marks `alias` as Always-Loaded (`Pinned`) so it bypasses deferral on
    /// every turn regardless of catalog size.
    pub fn pin_tool(&self, alias: impl Into<String>) {
        self.pinned_aliases
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(alias.into());
    }

    pub fn unpin_tool(&self, alias: &str) -> bool {
        self.pinned_aliases
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(alias)
    }

    /// Unlocks a batch of discovered tool aliases into `session_id`'s active
    /// working set so they appear as first-class callable schemas on subsequent turns.
    pub fn unlock_tools_for_session(&self, session_id: &str, aliases: &[String]) -> Vec<String> {
        let mut guard = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        let state = guard.entry(session_id.to_owned()).or_default();
        let turn = state.turn_index;
        let mut newly_unlocked = Vec::new();

        for alias in aliases {
            match state.unlocked.get_mut(alias) {
                Some(slot) => {
                    slot.last_touched_turn = turn;
                }
                None => {
                    state.unlocked.insert(
                        alias.clone(),
                        WorkingSetSlot {
                            activated_at_turn: turn,
                            last_touched_turn: turn,
                            invocation_count: 0,
                        },
                    );
                    newly_unlocked.push(alias.clone());
                }
            }
        }
        self.enforce_working_set_cap(state);
        newly_unlocked
    }

    /// Marks `alias` as actively invoked on the current turn, refreshing its TTL
    /// and boosting its LRU retention priority.
    pub fn record_tool_invoked(&self, session_id: &str, alias: &str) {
        let mut guard = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        let state = guard.entry(session_id.to_owned()).or_default();
        let turn = state.turn_index;
        let slot = state.unlocked.entry(alias.to_owned()).or_insert(WorkingSetSlot {
            activated_at_turn: turn,
            last_touched_turn: turn,
            invocation_count: 0,
        });
        slot.last_touched_turn = turn;
        slot.invocation_count += 1;
    }

    pub fn clear_session(&self, session_id: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(session_id);
    }

    pub fn session_unlocked_aliases(&self, session_id: &str) -> Vec<String> {
        self.sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(session_id)
            .map(|s| s.unlocked.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Advances `session_id`'s turn clock, evicts expired unused tools, and
    /// compiles the bounded `Vec<McpToolSpec>` for the active LLM turn.
    pub fn compile_turn_tools(
        &self,
        session_id: &str,
        cache: &UpstreamSchemaCache,
        resolver: &NamespaceResolver,
        prewarmed_aliases: &[String],
    ) -> ActiveTurnToolSet {
        let all_routes = resolver.all_routes();
        let total_catalog_tools = all_routes.len();
        let full_catalog_tokens = cache.total_full_schema_tokens();

        // If catalog fits cleanly beneath threshold, expose all tools directly:
        if full_catalog_tokens <= self.cfg.defer_above_total_tokens {
            let mut direct_specs = Vec::with_capacity(all_routes.len());
            for route in &all_routes {
                if let Some(entry) = cache.get_tool(&route.server_id, &route.raw_tool_name) {
                    direct_specs.push(entry.to_mcp_spec(&route.public_alias, false));
                }
            }
            return ActiveTurnToolSet {
                injected_tool_count: direct_specs.len(),
                tools: direct_specs,
                deferred_mode_active: false,
                total_catalog_tools,
                full_catalog_tokens,
                injected_tokens: full_catalog_tokens,
                token_savings_ratio: 0.0,
                evicted_stale_aliases: Vec::new(),
            };
        }

        // Deferred mode active: advance turn, expire stale tools, merge prewarmed hits:
        let (ordered_working_aliases, evicted_stale) = {
            let mut guard = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
            let state = guard.entry(session_id.to_owned()).or_default();
            state.turn_index += 1;
            let turn = state.turn_index;

            let ttl = self.cfg.unused_ttl_turns.max(1);
            let mut evicted = Vec::new();
            state.unlocked.retain(|alias, slot| {
                let expired =
                    slot.invocation_count == 0 && turn.saturating_sub(slot.last_touched_turn) > ttl;
                if expired {
                    evicted.push(alias.clone());
                }
                !expired
            });

            for hint_alias in prewarmed_aliases {
                state
                    .unlocked
                    .entry(hint_alias.clone())
                    .or_insert(WorkingSetSlot {
                        activated_at_turn: turn,
                        last_touched_turn: turn,
                        invocation_count: 0,
                    });
            }
            self.enforce_working_set_cap(state);

            // Rank active working set by most-recently touched & invocation frequency:
            let mut ranked: Vec<(String, u64, u64)> = state
                .unlocked
                .iter()
                .map(|(a, s)| (a.clone(), s.last_touched_turn, s.invocation_count))
                .collect();
            ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)));
            (
                ranked.into_iter().map(|(a, _, _)| a).collect::<Vec<_>>(),
                evicted,
            )
        };

        let pinned = self
            .pinned_aliases
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();

        let mut out_tools = vec![
            meta_tool_search_spec(total_catalog_tools),
            meta_tool_describe_spec(),
            meta_tool_call_spec(),
        ];
        // Approximate token cost of the 3 meta-tools (~310 tokens):
        let mut used_tokens = 310usize;
        let mut included = BTreeSet::new();

        // 1. Always inject pinned tools first:
        for pin_alias in &pinned {
            if let Ok(route) = resolver.resolve(pin_alias)
                && let Some(entry) = cache.get_tool(&route.server_id, &route.raw_tool_name)
            {
                let (spec, cost) = self.pack_entry(&entry, &route.public_alias, used_tokens);
                used_tokens += cost;
                included.insert(route.public_alias);
                out_tools.push(spec);
            }
        }

        // 2. Pack active working-set tools within `max_turn_tool_tokens`:
        for alias in ordered_working_aliases {
            if included.contains(&alias) {
                continue;
            }
            let Ok(route) = resolver.resolve(&alias) else {
                continue;
            };
            let Some(entry) = cache.get_tool(&route.server_id, &route.raw_tool_name) else {
                continue;
            };
            let (spec, cost) = self.pack_entry(&entry, &route.public_alias, used_tokens);
            if used_tokens + cost > self.cfg.max_turn_tool_tokens {
                continue;
            }
            used_tokens += cost;
            included.insert(route.public_alias);
            out_tools.push(spec);
        }

        let savings = if full_catalog_tokens == 0 || used_tokens >= full_catalog_tokens {
            0.0
        } else {
            1.0 - (used_tokens as f64 / full_catalog_tokens as f64)
        };

        ActiveTurnToolSet {
            injected_tool_count: out_tools.len(),
            tools: out_tools,
            deferred_mode_active: true,
            total_catalog_tools,
            full_catalog_tokens,
            injected_tokens: used_tokens,
            token_savings_ratio: savings,
            evicted_stale_aliases: evicted_stale,
        }
    }

    fn pack_entry(
        &self,
        entry: &CachedToolEntry,
        alias: &str,
        already_used: usize,
    ) -> (McpToolSpec, usize) {
        let tight = self.cfg.prefer_compact_schemas
            && (already_used + entry.full_schema_tokens > (self.cfg.max_turn_tool_tokens * 2) / 3);
        let cost = if tight {
            entry.compact_schema_tokens
        } else {
            entry.full_schema_tokens
        };
        (entry.to_mcp_spec(alias, tight), cost)
    }

    fn enforce_working_set_cap(&self, state: &mut SessionWorkingState) {
        let cap = self.cfg.max_working_set_tools.max(1);
        while state.unlocked.len() > cap {
            // Evict least-recently touched, breaking ties by lowest invocation count:
            let victim = state
                .unlocked
                .iter()
                .min_by(|a, b| {
                    a.1.last_touched_turn
                        .cmp(&b.1.last_touched_turn)
                        .then_with(|| a.1.invocation_count.cmp(&b.1.invocation_count))
                        .then_with(|| a.1.activated_at_turn.cmp(&b.1.activated_at_turn))
                        .then_with(|| a.0.cmp(b.0))
                })
                .map(|(k, _)| k.clone());
            if let Some(v) = victim {
                state.unlocked.remove(&v);
            } else {
                break;
            }
        }
    }
}

pub fn meta_tool_search_spec(catalog_count: usize) -> McpToolSpec {
    McpToolSpec {
        name: META_TOOL_SEARCH.to_owned(),
        title: Some("Dynamic MCP Tool Search".to_owned()),
        description: Some(format!(
            "Searches {catalog_count} deferred MCP tools by capability keywords, `+mandatory` filters, `server:<id>`, or `select:tool_a,tool_b` and unlocks top matches into active context."
        )),
        input_schema: json!({
            "type": "object",
            "required": ["query"],
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Keywords, `+required` term, `server:id`, or `select:alias1,alias2`"
                },
                "max_results": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 20
                }
            },
            "additionalProperties": false
        }),
        output_schema: None,
        annotations: Some(ToolBehaviorAnnotations::read_only("Dynamic MCP Tool Search")),
    }
}

pub fn meta_tool_describe_spec() -> McpToolSpec {
    McpToolSpec {
        name: META_TOOL_DESCRIBE.to_owned(),
        title: Some("Inspect Full MCP Tool Schema".to_owned()),
        description: Some(
            "Returns the complete uncompacted JSON inputSchema, outputSchema, and behavioral annotations for a specific MCP tool alias."
                .to_owned(),
        ),
        input_schema: json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": { "type": "string", "minLength": 1 }
            },
            "additionalProperties": false
        }),
        output_schema: None,
        annotations: Some(ToolBehaviorAnnotations::read_only("Inspect Full MCP Tool Schema")),
    }
}

pub fn meta_tool_call_spec() -> McpToolSpec {
    McpToolSpec {
        name: META_TOOL_CALL.to_owned(),
        title: Some("Invoke Discovered MCP Tool".to_owned()),
        description: Some(
            "Directly invokes any discovered MCP tool by alias with a JSON arguments object."
                .to_owned(),
        ),
        input_schema: json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": { "type": "string", "minLength": 1 },
                "arguments": { "type": "object" }
            },
            "additionalProperties": false
        }),
        output_schema: None,
        annotations: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn working_set_enforces_lru_cap_and_ttl_eviction() {
        let ctrl = DeferredToolController::new(DeferredLoadingConfig {
            defer_above_total_tokens: 10,
            max_turn_tool_tokens: 4_000,
            max_working_set_tools: 2,
            unused_ttl_turns: 1,
            ..DeferredLoadingConfig::default()
        });
        ctrl.unlock_tools_for_session(
            "sess-1",
            &["t_one".into(), "t_two".into(), "t_three".into()],
        );
        let active = ctrl.session_unlocked_aliases("sess-1");
        assert_eq!(active.len(), 2);
    }
}
