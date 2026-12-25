//! Content-Addressed Upstream Tool Schema Cache.
//! Computes canonical SHA-256 fingerprints over JSON Schemas, estimates LLM
//! prompt token costs, compacts verbose schemas for active turns while keeping
//! full schemas for `tool_describe`, and persists cold-start JSON snapshots.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, RwLock as StdRwLock};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::mcp_hub::HubResult;
use crate::mcp_hub::protocol::now_epoch_ms;
use crate::mcp_hub::server::tools_provider::{McpToolSpec, ToolBehaviorAnnotations};

/// Cached tool record enriched with content digest, token budget estimate, and
/// pre-compacted input schema for low-overhead LLM prompt injection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CachedToolEntry {
    pub server_id: String,
    pub raw_tool_name: String,
    pub title: Option<String>,
    pub description: String,
    pub full_input_schema: Value,
    pub compact_input_schema: Value,
    pub output_schema: Option<Value>,
    pub annotations: Option<ToolBehaviorAnnotations>,
    pub schema_sha256: String,
    pub full_schema_tokens: usize,
    pub compact_schema_tokens: usize,
    pub cached_at_ms: i64,
}

impl CachedToolEntry {
    pub fn from_spec(server_id: &str, spec: &McpToolSpec, max_desc_chars: usize) -> Self {
        let description = spec.description.clone().unwrap_or_default();
        let compact_input = compact_json_schema(&spec.input_schema, max_desc_chars, 0);
        let canonical = canonicalize_json(&spec.input_schema);
        let digest_input = serde_json::json!({
            "name": spec.name,
            "description": description,
            "input": canonical,
            "output": spec.output_schema.as_ref().map(canonicalize_json),
        });
        let schema_sha256 = sha256_hex_str(&digest_input.to_string());
        let full_schema_tokens =
            estimate_tool_tokens(&spec.name, &description, &spec.input_schema);
        let compact_desc = truncate_utf8_chars(&description, max_desc_chars);
        let compact_schema_tokens =
            estimate_tool_tokens(&spec.name, &compact_desc, &compact_input);

        Self {
            server_id: server_id.to_owned(),
            raw_tool_name: spec.name.clone(),
            title: spec.title.clone(),
            description,
            full_input_schema: spec.input_schema.clone(),
            compact_input_schema: compact_input,
            output_schema: spec.output_schema.clone(),
            annotations: spec.annotations.clone(),
            schema_sha256,
            full_schema_tokens,
            compact_schema_tokens,
            cached_at_ms: now_epoch_ms(),
        }
    }

    pub fn to_mcp_spec(&self, public_name: &str, use_compact: bool) -> McpToolSpec {
        McpToolSpec {
            name: public_name.to_owned(),
            title: self.title.clone(),
            description: Some(if use_compact {
                truncate_utf8_chars(&self.description, 240)
            } else {
                self.description.clone()
            }),
            input_schema: if use_compact {
                self.compact_input_schema.clone()
            } else {
                self.full_input_schema.clone()
            },
            output_schema: if use_compact {
                None
            } else {
                self.output_schema.clone()
            },
            annotations: self.annotations.clone(),
        }
    }
}

/// Summary of changes detected when refreshing a server's tool catalog.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaRefreshDelta {
    pub server_id: String,
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub removed: Vec<String>,
    pub unchanged: usize,
    pub server_catalog_sha256: String,
}

impl SchemaRefreshDelta {
    pub fn has_changes(&self) -> bool {
        !self.added.is_empty() || !self.modified.is_empty() || !self.removed.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedCacheSnapshot {
    format_version: u32,
    saved_at_ms: i64,
    servers: BTreeMap<String, Vec<CachedToolEntry>>,
}

/// Recursively canonicalizes JSON values with lexicographically sorted keys
/// (`serde_json::Map` preserves insertion order when `preserve_order` is active,
/// so explicit sorting guarantees deterministic SHA-256 digests).
pub fn canonicalize_json(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut sorted_keys: Vec<&String> = map.keys().collect();
            sorted_keys.sort();
            let mut out = Map::with_capacity(map.len());
            for k in sorted_keys {
                if let Some(v) = map.get(k) {
                    out.insert(k.clone(), canonicalize_json(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_json).collect()),
        other => other.clone(),
    }
}

/// Computes a lowercase hex SHA-256 digest of `text`.
pub fn sha256_hex_str(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Compacts verbose JSON Schema metadata (`$schema`, `$comment`, `examples`,
/// `title`, long nested `description` paragraphs) while preserving all type,
/// enum, required, and property constraints needed by the LLM to form valid calls.
pub fn compact_json_schema(schema: &Value, max_desc_chars: usize, depth: usize) -> Value {
    if depth > 20 {
        return schema.clone();
    }
    match schema {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                if matches!(
                    k.as_str(),
                    "$schema" | "$id" | "$comment" | "examples" | "title"
                ) {
                    continue;
                }
                if k == "description"
                    && let Some(desc_str) = v.as_str()
                {
                    let trimmed = truncate_utf8_chars(desc_str.trim(), max_desc_chars);
                    if !trimmed.is_empty() {
                        out.insert(k.clone(), Value::String(trimmed));
                    }
                    continue;
                }
                if k == "properties"
                    && let Some(props) = v.as_object()
                {
                    let mut clean_props = Map::with_capacity(props.len());
                    for (pk, pv) in props {
                        clean_props.insert(
                            pk.clone(),
                            compact_json_schema(pv, max_desc_chars.min(120), depth + 1),
                        );
                    }
                    out.insert(k.clone(), Value::Object(clean_props));
                    continue;
                }
                out.insert(
                    k.clone(),
                    compact_json_schema(v, max_desc_chars, depth + 1),
                );
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(|item| compact_json_schema(item, max_desc_chars, depth + 1))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Calibrated BPE + CJK token cost estimator for an MCP tool definition
/// injected into an LLM's `tools` array (~3.7 ASCII bytes/token + structural
/// tool-wrapper framing overhead + 1.5 tokens per CJK Unified Ideograph).
pub fn estimate_tool_tokens(name: &str, description: &str, input_schema: &Value) -> usize {
    let serialized = serde_json::to_string(input_schema).unwrap_or_default();
    let base_framing = 16usize;
    base_framing
        + estimate_text_tokens(name)
        + estimate_text_tokens(description)
        + estimate_text_tokens(&serialized)
}

pub fn estimate_text_tokens(text: &str) -> usize {
    let mut ascii_bytes = 0usize;
    let mut cjk_or_wide = 0usize;
    let mut punctuation = 0usize;

    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_bytes += 1;
            if ch.is_ascii_punctuation() {
                punctuation += 1;
            }
        } else {
            cjk_or_wide += 1;
        }
    }
    let ascii_tokens = ascii_bytes.div_ceil(4) + punctuation.div_ceil(3);
    let wide_tokens = (cjk_or_wide * 3).div_ceil(2);
    (ascii_tokens + wide_tokens).max(usize::from(!text.is_empty()))
}

pub fn truncate_utf8_chars(input: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut count = 0usize;
    for (byte_idx, _) in input.char_indices() {
        if count == max_chars {
            let mut s = input[..byte_idx].trim_end().to_owned();
            s.push_str("...");
            return s;
        }
        count += 1;
    }
    input.to_owned()
}

#[derive(Debug)]
struct ServerCacheBucket {
    tools: BTreeMap<String, CachedToolEntry>,
    refreshed_at_ms: i64,
    catalog_sha256: String,
}

/// Thread-safe multi-server schema cache with TTL staleness checks, SHA-256
/// change detection, and atomic JSON disk snapshot persistence.
#[derive(Clone, Debug)]
pub struct UpstreamSchemaCache {
    buckets: Arc<StdRwLock<BTreeMap<String, ServerCacheBucket>>>,
    ttl_ms: i64,
    compact_desc_max_chars: usize,
}

impl Default for UpstreamSchemaCache {
    fn default() -> Self {
        Self::new(300_000, 160)
    }
}

impl UpstreamSchemaCache {
    pub fn new(ttl_ms: i64, compact_desc_max_chars: usize) -> Self {
        Self {
            buckets: Arc::new(StdRwLock::new(BTreeMap::new())),
            ttl_ms: ttl_ms.max(1_000),
            compact_desc_max_chars: compact_desc_max_chars.clamp(40, 2_000),
        }
    }

    /// Updates cached schemas for `server_id`, computing exact added/modified/
    /// removed deltas and an aggregate server catalog SHA-256 digest.
    pub fn upsert_server_tools(
        &self,
        server_id: &str,
        specs: &[McpToolSpec],
    ) -> SchemaRefreshDelta {
        let mut new_map = BTreeMap::new();
        for spec in specs {
            let entry = CachedToolEntry::from_spec(server_id, spec, self.compact_desc_max_chars);
            new_map.insert(spec.name.clone(), entry);
        }

        let mut composite_hasher = Sha256::new();
        for (tool_name, entry) in &new_map {
            composite_hasher.update(tool_name.as_bytes());
            composite_hasher.update(b":");
            composite_hasher.update(entry.schema_sha256.as_bytes());
            composite_hasher.update(b"\n");
        }
        let catalog_sha256 = {
            let bytes = composite_hasher.finalize();
            let mut s = String::with_capacity(64);
            for b in bytes {
                s.push_str(&format!("{b:02x}"));
            }
            s
        };

        let mut added = Vec::new();
        let mut modified = Vec::new();
        let mut removed = Vec::new();
        let mut unchanged = 0usize;

        let mut guard = self.buckets.write().unwrap_or_else(|p| p.into_inner());
        if let Some(prev) = guard.get(server_id) {
            for (name, new_entry) in &new_map {
                match prev.tools.get(name) {
                    None => added.push(name.clone()),
                    Some(old_entry) if old_entry.schema_sha256 != new_entry.schema_sha256 => {
                        modified.push(name.clone());
                    }
                    Some(_) => unchanged += 1,
                }
            }
            for old_name in prev.tools.keys() {
                if !new_map.contains_key(old_name) {
                    removed.push(old_name.clone());
                }
            }
        } else {
            added.extend(new_map.keys().cloned());
        }

        guard.insert(
            server_id.to_owned(),
            ServerCacheBucket {
                tools: new_map,
                refreshed_at_ms: now_epoch_ms(),
                catalog_sha256: catalog_sha256.clone(),
            },
        );

        SchemaRefreshDelta {
            server_id: server_id.to_owned(),
            added,
            modified,
            removed,
            unchanged,
            server_catalog_sha256: catalog_sha256,
        }
    }

    pub fn remove_server(&self, server_id: &str) -> bool {
        self.buckets
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .remove(server_id)
            .is_some()
    }

    pub fn is_fresh(&self, server_id: &str) -> bool {
        let now = now_epoch_ms();
        self.buckets
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(server_id)
            .is_some_and(|b| (now - b.refreshed_at_ms) <= self.ttl_ms)
    }

    pub fn server_catalog_sha256(&self, server_id: &str) -> Option<String> {
        self.buckets
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(server_id)
            .map(|b| b.catalog_sha256.clone())
    }

    pub fn get_tool(&self, server_id: &str, raw_tool_name: &str) -> Option<CachedToolEntry> {
        self.buckets
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(server_id)
            .and_then(|b| b.tools.get(raw_tool_name))
            .cloned()
    }

    pub fn all_entries(&self) -> Vec<CachedToolEntry> {
        let guard = self.buckets.read().unwrap_or_else(|p| p.into_inner());
        let mut out = Vec::new();
        for bucket in guard.values() {
            out.extend(bucket.tools.values().cloned());
        }
        out
    }

    pub fn total_tool_count(&self) -> usize {
        self.buckets
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .map(|b| b.tools.len())
            .sum()
    }

    pub fn total_full_schema_tokens(&self) -> usize {
        self.buckets
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .flat_map(|b| b.tools.values())
            .map(|e| e.full_schema_tokens)
            .sum()
    }

    /// Writes an atomic cold-start snapshot of all cached upstream tool schemas.
    pub fn save_snapshot_file(&self, path: &Path) -> HubResult<()> {
        let servers: BTreeMap<String, Vec<CachedToolEntry>> = self
            .buckets
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(sid, b)| (sid.clone(), b.tools.values().cloned().collect()))
            .collect();
        let snap = PersistedCacheSnapshot {
            format_version: 1,
            saved_at_ms: now_epoch_ms(),
            servers,
        };
        let bytes = serde_json::to_vec_pretty(&snap)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp_path = path.with_extension("json.tmp");
        fs::write(&tmp_path, bytes)?;
        fs::rename(&tmp_path, path)?;
        Ok(())
    }

    /// Pre-warms the cache from a cold-start snapshot file on disk.
    pub fn load_snapshot_file(&self, path: &Path) -> HubResult<usize> {
        let bytes = fs::read(path)?;
        let snap: PersistedCacheSnapshot = serde_json::from_slice(&bytes)?;
        let mut loaded = 0usize;
        let mut guard = self.buckets.write().unwrap_or_else(|p| p.into_inner());
        for (sid, entries) in snap.servers {
            let mut tools = BTreeMap::new();
            let mut hasher = Sha256::new();
            for entry in entries {
                hasher.update(entry.raw_tool_name.as_bytes());
                hasher.update(entry.schema_sha256.as_bytes());
                tools.insert(entry.raw_tool_name.clone(), entry);
                loaded += 1;
            }
            let catalog_sha256 = sha256_hex_str(&format!("{:?}", hasher.finalize()));
            guard.insert(
                sid,
                ServerCacheBucket {
                    tools,
                    refreshed_at_ms: snap.saved_at_ms,
                    catalog_sha256,
                },
            );
        }
        Ok(loaded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_digest_delta_detection_and_snapshot_persistence() {
        let cache = UpstreamSchemaCache::new(60_000, 80);
        let spec_a = McpToolSpec {
            name: "search_issues".into(),
            title: Some("Search Issues".into()),
            description: Some("A".repeat(200)),
            input_schema: json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "properties": { "q": { "type": "string", "examples": ["bug"] } },
                "required": ["q"]
            }),
            output_schema: None,
            annotations: None,
        };
        let d1 = cache.upsert_server_tools("github", std::slice::from_ref(&spec_a));
        assert_eq!(d1.added, vec!["search_issues"]);

        let d2 = cache.upsert_server_tools("github", std::slice::from_ref(&spec_a));
        assert!(!d2.has_changes());
        assert_eq!(d2.unchanged, 1);

        let entry = cache.get_tool("github", "search_issues").unwrap();
        assert!(entry.compact_schema_tokens < entry.full_schema_tokens);

        let dir = tempfile::tempdir().unwrap();
        let snap_path = dir.path().join("schemas.json");
        cache.save_snapshot_file(&snap_path).unwrap();

        let restored = UpstreamSchemaCache::default();
        assert_eq!(restored.load_snapshot_file(&snap_path).unwrap(), 1);
    }
}
