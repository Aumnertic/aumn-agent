//! Deterministic MCP Namespace Collision Resolver & 64-Char LLM Alias Router.
//! Sanitizes arbitrary upstream `(server_id, raw_tool_name)` pairs into strict
//! `[a-zA-Z0-9_-]{1,64}` tool names accepted by OpenAI, Anthropic, and Gemini,
//! resolving multi-server name collisions via server priority and SHA-256
//! short suffixes while maintaining `O(log N)` bidirectional lookup.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock as StdRwLock};

use serde::{Deserialize, Serialize};

use crate::mcp_hub::protocol::JsonRpcError;
use crate::mcp_hub::router::schema_cache::sha256_hex_str;

/// Maximum identifier length accepted across major frontier LLM tool-call APIs.
pub const MAX_LLM_TOOL_NAME_LEN: usize = 64;

/// Strategy governing how upstream tool names are projected into the LLM's
/// flat tool namespace.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NamespaceStrategy {
    /// Unambiguous tools from the highest-priority server keep bare names
    /// (unless colliding with reserved native tools); conflicting peers get
    /// `mcp__<server>__<tool>`.
    #[default]
    BareIfUniqueElsePrefixed,
    /// Every upstream MCP tool is prefixed as `mcp__<server>__<tool>`.
    AlwaysPrefixed,
}

/// Resolved bidirectional routing record for an upstream MCP tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AliasedToolRoute {
    pub public_alias: String,
    pub server_id: String,
    pub raw_tool_name: String,
    pub server_priority: i32,
    pub had_collision: bool,
    pub was_truncated: bool,
}

/// Input candidate fed into a namespace rebuild pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolRouteCandidate {
    pub server_id: String,
    pub raw_tool_name: String,
    pub server_priority: i32,
}

/// Report summarizing a namespace rebuild across all active upstream servers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamespaceRebuildReport {
    pub total_routes: usize,
    pub collisions_resolved: usize,
    pub truncated_identifiers: usize,
}

#[derive(Debug, Default)]
struct RoutingTables {
    by_alias: BTreeMap<String, AliasedToolRoute>,
    by_qualified: BTreeMap<(String, String), String>,
}

/// Sanitizes an arbitrary identifier fragment into `[a-zA-Z0-9_-]+`, collapsing
/// consecutive underscores and stripping leading/trailing separators where safe.
pub fn sanitize_identifier_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_underscore = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' {
            out.push(ch);
            prev_underscore = false;
        } else if !prev_underscore {
            out.push('_');
            prev_underscore = true;
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "tool".to_owned()
    } else if trimmed.as_bytes()[0].is_ascii_digit() {
        format!("t_{trimmed}")
    } else {
        trimmed.to_owned()
    }
}

/// Enforces the 64-character LLM identifier ceiling. When `candidate` exceeds
/// `MAX_LLM_TOOL_NAME_LEN`, truncates cleanly and appends a deterministic 8-hex
/// SHA-256 suffix derived from `canonical_seed` so distinct tools sharing a
/// 56-character prefix never collide.
pub fn fit_llm_identifier_limit(candidate: &str, canonical_seed: &str) -> (String, bool) {
    if candidate.len() <= MAX_LLM_TOOL_NAME_LEN {
        return (candidate.to_owned(), false);
    }
    let hash8 = &sha256_hex_str(canonical_seed)[..8];
    let prefix_budget = MAX_LLM_TOOL_NAME_LEN - 9; // `<55 chars>_<8 hex>` = 64
    let prefix = &candidate[..prefix_budget];
    let clean_prefix = prefix.trim_end_matches('_');
    (format!("{clean_prefix}_{hash8}"), true)
}

/// Thread-safe namespace collision resolver and bidirectional alias router.
#[derive(Clone, Debug)]
pub struct NamespaceResolver {
    strategy: NamespaceStrategy,
    reserved_native_names: Arc<BTreeSet<String>>,
    custom_overrides: Arc<StdRwLock<BTreeMap<(String, String), String>>>,
    tables: Arc<StdRwLock<RoutingTables>>,
}

impl Default for NamespaceResolver {
    fn default() -> Self {
        Self::new(
            NamespaceStrategy::BareIfUniqueElsePrefixed,
            [
                "tool_search",
                "tool_describe",
                "tool_call",
                "codeact_execute",
                "shell",
                "read",
                "write",
                "edit",
            ],
        )
    }
}

impl NamespaceResolver {
    pub fn new<I, S>(strategy: NamespaceStrategy, reserved_native: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            strategy,
            reserved_native_names: Arc::new(reserved_native.into_iter().map(Into::into).collect()),
            custom_overrides: Arc::new(StdRwLock::new(BTreeMap::new())),
            tables: Arc::new(StdRwLock::new(RoutingTables::default())),
        }
    }

    pub fn set_custom_override(
        &self,
        server_id: impl Into<String>,
        raw_tool_name: impl Into<String>,
        desired_alias: impl Into<String>,
    ) {
        let sanitized = sanitize_identifier_segment(&desired_alias.into());
        self.custom_overrides
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .insert((server_id.into(), raw_tool_name.into()), sanitized);
    }

    /// Rebuilds the complete alias table deterministically across all candidate
    /// upstream tools. Ordering is independent of discovery arrival order!
    pub fn rebuild(&self, mut candidates: Vec<ToolRouteCandidate>) -> NamespaceRebuildReport {
        // Sort deterministically: higher priority first, then lexicographic server_id & raw_tool_name.
        candidates.sort_by(|a, b| {
            b.server_priority
                .cmp(&a.server_priority)
                .then_with(|| a.server_id.cmp(&b.server_id))
                .then_with(|| a.raw_tool_name.cmp(&b.raw_tool_name))
        });

        // Count how many servers expose the same sanitized bare tool name:
        let mut bare_occurrences: BTreeMap<String, usize> = BTreeMap::new();
        for c in &candidates {
            let bare = sanitize_identifier_segment(&c.raw_tool_name);
            *bare_occurrences.entry(bare).or_insert(0) += 1;
        }

        let overrides = self
            .custom_overrides
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let mut occupied: BTreeSet<String> = (*self.reserved_native_names).clone();
        let mut by_alias = BTreeMap::new();
        let mut by_qualified = BTreeMap::new();
        let mut report = NamespaceRebuildReport::default();

        for c in candidates {
            let qualified_key = (c.server_id.clone(), c.raw_tool_name.clone());
            let canonical_seed = format!("{}::{}", c.server_id, c.raw_tool_name);
            let bare_sanitized = sanitize_identifier_segment(&c.raw_tool_name);
            let server_sanitized = sanitize_identifier_segment(&c.server_id);
            let multi_server_conflict =
                bare_occurrences.get(&bare_sanitized).copied().unwrap_or(0) > 1;
            let reserved_conflict = self.reserved_native_names.contains(&bare_sanitized);

            let (desired_base, mut had_collision) =
                if let Some(custom) = overrides.get(&qualified_key) {
                    (custom.clone(), false)
                } else {
                    match self.strategy {
                        NamespaceStrategy::AlwaysPrefixed => {
                            (format!("mcp__{server_sanitized}__{bare_sanitized}"), false)
                        }
                        NamespaceStrategy::BareIfUniqueElsePrefixed => {
                            if !reserved_conflict && !occupied.contains(&bare_sanitized) {
                                // Highest-priority server wins the bare name; lower-priority
                                // colliding peers fall back to prefixed names below.
                                (bare_sanitized.clone(), false)
                            } else {
                                (
                                    format!("mcp__{server_sanitized}__{bare_sanitized}"),
                                    multi_server_conflict || reserved_conflict,
                                )
                            }
                        }
                    }
                };

            let (mut alias, mut was_truncated) =
                fit_llm_identifier_limit(&desired_base, &canonical_seed);

            // Guarantee uniqueness even under degenerate sanitization collisions:
            if occupied.contains(&alias) {
                had_collision = true;
                let prefixed = format!("mcp__{server_sanitized}__{bare_sanitized}");
                let (pref_fit, pref_trunc) = fit_llm_identifier_limit(&prefixed, &canonical_seed);
                was_truncated |= pref_trunc;
                alias = pref_fit;

                let mut salt = 1u32;
                while occupied.contains(&alias) {
                    let salted_seed = format!("{canonical_seed}#{salt}");
                    let forced = format!("{prefixed}_{}", &sha256_hex_str(&salted_seed)[..6]);
                    let (salted_fit, _) = fit_llm_identifier_limit(&forced, &salted_seed);
                    alias = salted_fit;
                    was_truncated = true;
                    salt += 1;
                }
            }

            if had_collision {
                report.collisions_resolved += 1;
            }
            if was_truncated {
                report.truncated_identifiers += 1;
            }
            occupied.insert(alias.clone());

            let route = AliasedToolRoute {
                public_alias: alias.clone(),
                server_id: c.server_id,
                raw_tool_name: c.raw_tool_name,
                server_priority: c.server_priority,
                had_collision,
                was_truncated,
            };
            by_qualified.insert(qualified_key, alias.clone());
            by_alias.insert(alias, route);
            report.total_routes += 1;
        }

        let mut guard = self.tables.write().unwrap_or_else(|p| p.into_inner());
        guard.by_alias = by_alias;
        guard.by_qualified = by_qualified;
        report
    }

    /// Resolves an LLM-invoked tool identifier (either public alias or explicit
    /// `server_id::raw_tool_name` syntax) back to its target route.
    pub fn resolve(&self, tool_identifier: &str) -> Result<AliasedToolRoute, JsonRpcError> {
        let trimmed = tool_identifier.trim();
        let guard = self.tables.read().unwrap_or_else(|p| p.into_inner());
        if let Some(route) = guard.by_alias.get(trimmed) {
            return Ok(route.clone());
        }
        if let Some((srv, raw)) = trimmed.split_once("::")
            && let Some(alias) = guard.by_qualified.get(&(srv.to_owned(), raw.to_owned()))
            && let Some(route) = guard.by_alias.get(alias)
        {
            return Ok(route.clone());
        }
        Err(JsonRpcError::invalid_params(format!(
            "unregistered MCP tool alias or identifier `{trimmed}`"
        )))
    }

    pub fn alias_for(&self, server_id: &str, raw_tool_name: &str) -> Option<String> {
        self.tables
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .by_qualified
            .get(&(server_id.to_owned(), raw_tool_name.to_owned()))
            .cloned()
    }

    pub fn all_routes(&self) -> Vec<AliasedToolRoute> {
        self.tables
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .by_alias
            .values()
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_multi_server_collisions_reserved_names_and_64_char_truncation() {
        let resolver = NamespaceResolver::default();
        let long_tool_a = format!("{}_alpha", "enterprise_kubernetes_deployment_rollout_manager");
        let long_tool_b = format!("{}_bravo", "enterprise_kubernetes_deployment_rollout_manager");

        let report = resolver.rebuild(vec![
            ToolRouteCandidate {
                server_id: "github_secondary".into(),
                raw_tool_name: "list_issues".into(),
                server_priority: 50,
            },
            ToolRouteCandidate {
                server_id: "github_primary".into(),
                raw_tool_name: "list_issues".into(),
                server_priority: 100,
            },
            ToolRouteCandidate {
                server_id: "fs_srv".into(),
                raw_tool_name: "read".into(), // reserved native collision
                server_priority: 200,
            },
            ToolRouteCandidate {
                server_id: "k8s_cluster_prod".into(),
                raw_tool_name: long_tool_a.clone(),
                server_priority: 10,
            },
            ToolRouteCandidate {
                server_id: "k8s_cluster_prod".into(),
                raw_tool_name: long_tool_b.clone(),
                server_priority: 10,
            },
        ]);

        assert_eq!(report.total_routes, 5);
        assert!(report.collisions_resolved >= 2);
        assert_eq!(
            resolver.alias_for("github_primary", "list_issues").unwrap(),
            "list_issues"
        );
        assert_eq!(
            resolver
                .alias_for("github_secondary", "list_issues")
                .unwrap(),
            "mcp__github_secondary__list_issues"
        );
        assert_eq!(
            resolver.alias_for("fs_srv", "read").unwrap(),
            "mcp__fs_srv__read"
        );

        let a_alias = resolver.alias_for("k8s_cluster_prod", &long_tool_a).unwrap();
        let b_alias = resolver.alias_for("k8s_cluster_prod", &long_tool_b).unwrap();
        assert!(a_alias.len() <= MAX_LLM_TOOL_NAME_LEN);
        assert!(b_alias.len() <= MAX_LLM_TOOL_NAME_LEN);
        assert_ne!(a_alias, b_alias);
        assert_eq!(
            resolver.resolve(&a_alias).unwrap().raw_tool_name,
            long_tool_a
        );
    }
}
