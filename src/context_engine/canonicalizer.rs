//! KV-Cache Prefix-Stability Canonicalizer & Divergence Analyzer.
//!
//! Ensures static system instructions, tool JSON Schemas, and pinned workspace resources
//! serialize in a strictly deterministic, byte-identical prefix layout across turns so
//! provider KV caches achieve maximum prefix hit rates.

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::types::{
    CompiledSegment, ContextSlotKind, PinnedResource, StabilityTier, ToolSchemaSpec,
};
use super::{ContextEngineError, DigestHex, Result};

/// Configuration controlling volatile header scrubbing and schema canonicalization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalizerConfig {
    /// Extract volatile clock/timestamp/request-id lines out of static system instructions.
    pub scrub_volatile_system_lines: bool,
    /// Normalize `\r\n` to `\n` and trim trailing horizontal whitespace on static text blocks.
    pub normalize_line_endings: bool,
    /// Strip non-semantic metadata keys (`$comment`, `x-generated-at`, etc.) from JSON Schemas.
    pub strip_volatile_schema_keys: bool,
    /// Sort core non-deferrable tools ahead of dynamically loaded deferrable tools.
    pub partition_deferrable_tools_to_tail: bool,
}

impl Default for CanonicalizerConfig {
    fn default() -> Self {
        Self {
            scrub_volatile_system_lines: true,
            normalize_line_endings: true,
            strip_volatile_schema_keys: true,
            partition_deferrable_tools_to_tail: true,
        }
    }
}

/// Volatile runtime line or token extracted from a static header to protect KV-cache stability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedVolatileNote {
    pub reason: String,
    pub original_line_index: usize,
    pub extracted_text: String,
}

/// Result of scrubbing static system instructions for cache-busting runtime jitter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrubbedSystemPrompt {
    pub stable_prefix_text: String,
    pub fingerprint: DigestHex,
    pub extracted_notes: Vec<ExtractedVolatileNote>,
}

impl ScrubbedSystemPrompt {
    /// Formats extracted volatile notes into a compact trailing turn-context reminder block.
    pub fn render_volatile_tail_note(&self) -> Option<String> {
        if self.extracted_notes.is_empty() {
            return None;
        }
        let mut out = String::from("<runtime_turn_metadata>\n");
        for note in &self.extracted_notes {
            out.push_str(&note.extracted_text);
            out.push('\n');
        }
        out.push_str("</runtime_turn_metadata>");
        Some(out)
    }
}

/// Canonicalized bundle of static instructions, sorted tool schemas, and ordered resources.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanonicalPrefixBundle {
    pub system_prompt: ScrubbedSystemPrompt,
    pub canonical_tools: Vec<ToolSchemaSpec>,
    pub tools_fingerprint: DigestHex,
    pub ordered_resources: Vec<PinnedResource>,
    pub resources_fingerprint: DigestHex,
}

/// Root-cause classification when turn `T` diverges from turn `T-1` inside the prefix window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrefixDivergenceCause {
    /// All compiled segments match byte-for-byte.
    Identical,
    /// Previous turn's prefix is an exact prefix of the current turn (ideal append-only turn).
    PureAppendExtension,
    /// Static system/developer instructions changed at byte offset 0.
    SystemInstructionMutated { segment_id: String },
    /// Tool schema registry changed (tool added, removed, or schema mutated) mid-prefix.
    ToolSetMutated { segment_id: String },
    /// A pinned workspace file or project context resource was edited or evicted.
    PinnedContextMutated { segment_id: String },
    /// Earlier conversation history was compacted, truncated, or rewritten.
    HistoryCompactedOrRewritten {
        segment_id: String,
        diverged_at_segment_index: usize,
    },
}

/// Diagnostic diff report comparing compiled prefix segments across two consecutive turns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrefixDiffReport {
    pub previous_total_tokens: usize,
    pub current_total_tokens: usize,
    pub shared_prefix_segments: usize,
    pub shared_prefix_tokens: usize,
    pub invalidated_previous_tokens: usize,
    pub newly_appended_tokens: usize,
    pub prefix_reuse_ratio: f64,
    pub cause: PrefixDivergenceCause,
}

/// Deterministic canonicalizer for system instructions, JSON tool schemas, and pinned resources.
#[derive(Debug, Clone)]
pub struct PrefixCanonicalizer {
    config: CanonicalizerConfig,
    iso_timestamp_re: Regex,
    uuid_re: Regex,
    volatile_kv_re: Regex,
}

impl Default for PrefixCanonicalizer {
    fn default() -> Self {
        Self::new(CanonicalizerConfig::default()).expect("built-in canonicalizer regexes are valid")
    }
}

impl PrefixCanonicalizer {
    /// Constructs a new [`PrefixCanonicalizer`] with pre-compiled volatile token detectors.
    pub fn new(config: CanonicalizerConfig) -> Result<Self> {
        let iso_timestamp_re = Regex::new(
            r"\b\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})\b",
        )
        .map_err(|e| ContextEngineError::InvalidPattern {
            pattern: "iso_timestamp".to_owned(),
            reason: e.to_string(),
        })?;

        let uuid_re = Regex::new(
            r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}\b",
        )
        .map_err(|e| ContextEngineError::InvalidPattern {
            pattern: "uuid".to_owned(),
            reason: e.to_string(),
        })?;

        let volatile_kv_re = Regex::new(
            r"(?i)^\s*(?:current[ _-]?time|timestamp|now|server[ _-]?time|request[ _-]?id|trace[ _-]?id|session[ _-]?nonce|turn[ _-]?timestamp)\s*[:=]",
        )
        .map_err(|e| ContextEngineError::InvalidPattern {
            pattern: "volatile_kv".to_owned(),
            reason: e.to_string(),
        })?;

        Ok(Self {
            config,
            iso_timestamp_re,
            uuid_re,
            volatile_kv_re,
        })
    }

    /// Returns a reference to the active canonicalizer configuration.
    pub const fn config(&self) -> &CanonicalizerConfig {
        &self.config
    }

    /// Canonicalizes system instructions, tool schemas, and pinned resources into a deterministic bundle.
    pub fn canonicalize_bundle(
        &self,
        raw_system_prompt: &str,
        tools: &[ToolSchemaSpec],
        resources: &[PinnedResource],
    ) -> CanonicalPrefixBundle {
        let system_prompt = self.scrub_system_instructions(raw_system_prompt);
        let canonical_tools = self.canonicalize_tools(tools);
        let tools_serialized = serde_json::to_string(&canonical_tools).unwrap_or_default();
        let tools_fingerprint = CompiledSegment::compute_fingerprint(
            ContextSlotKind::ToolSchemas,
            "tools",
            &tools_serialized,
        );

        let ordered_resources = self.canonicalize_resources(resources);
        let mut res_hash_input = String::new();
        for res in &ordered_resources {
            res_hash_input.push_str(&res.resource_id);
            res_hash_input.push('\x1e');
            res_hash_input.push_str(&res.uri);
            res_hash_input.push('\x1e');
            res_hash_input.push_str(&res.content);
            res_hash_input.push('\x1d');
        }
        let resources_fingerprint = CompiledSegment::compute_fingerprint(
            ContextSlotKind::PinnedProjectContext,
            "resources",
            &res_hash_input,
        );

        CanonicalPrefixBundle {
            system_prompt,
            canonical_tools,
            tools_fingerprint,
            ordered_resources,
            resources_fingerprint,
        }
    }

    /// Scrubs volatile timestamps, request IDs, and ephemeral lines out of static system instructions.
    pub fn scrub_system_instructions(&self, raw: &str) -> ScrubbedSystemPrompt {
        let normalized = if self.config.normalize_line_endings {
            normalize_text_whitespace(raw)
        } else {
            raw.to_owned()
        };

        if !self.config.scrub_volatile_system_lines {
            let fp = CompiledSegment::compute_fingerprint(
                ContextSlotKind::StaticInstructions,
                "system",
                &normalized,
            );
            return ScrubbedSystemPrompt {
                stable_prefix_text: normalized,
                fingerprint: fp,
                extracted_notes: Vec::new(),
            };
        }

        let mut stable_lines = Vec::new();
        let mut extracted_notes = Vec::new();

        for (idx, line) in normalized.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                stable_lines.push(String::new());
                continue;
            }

            if self.volatile_kv_re.is_match(trimmed) {
                extracted_notes.push(ExtractedVolatileNote {
                    reason: "volatile_header_key".to_owned(),
                    original_line_index: idx,
                    extracted_text: trimmed.to_owned(),
                });
                continue;
            }

            if self.iso_timestamp_re.is_match(trimmed) && line_looks_like_ephemeral_status(trimmed)
            {
                extracted_notes.push(ExtractedVolatileNote {
                    reason: "ephemeral_iso_timestamp_line".to_owned(),
                    original_line_index: idx,
                    extracted_text: trimmed.to_owned(),
                });
                continue;
            }

            if self.uuid_re.is_match(trimmed) && line_looks_like_ephemeral_id(trimmed) {
                extracted_notes.push(ExtractedVolatileNote {
                    reason: "ephemeral_uuid_line".to_owned(),
                    original_line_index: idx,
                    extracted_text: trimmed.to_owned(),
                });
                continue;
            }

            stable_lines.push(line.to_owned());
        }

        // Collapse consecutive blank gaps left behind by extracted volatile lines (max 1 empty line).
        let mut collapsed = String::with_capacity(normalized.len());
        let mut prev_blank = false;
        for line in stable_lines {
            let is_blank = line.trim().is_empty();
            if is_blank && prev_blank {
                continue;
            }
            if !collapsed.is_empty() {
                collapsed.push('\n');
            }
            collapsed.push_str(&line);
            prev_blank = is_blank;
        }
        let stable_prefix_text = collapsed.trim().to_owned();
        let fingerprint = CompiledSegment::compute_fingerprint(
            ContextSlotKind::StaticInstructions,
            "system",
            &stable_prefix_text,
        );

        ScrubbedSystemPrompt {
            stable_prefix_text,
            fingerprint,
            extracted_notes,
        }
    }

    /// Deterministically sorts tool declarations and recursively canonicalizes their JSON Schemas.
    pub fn canonicalize_tools(&self, tools: &[ToolSchemaSpec]) -> Vec<ToolSchemaSpec> {
        let mut out: Vec<ToolSchemaSpec> = tools
            .iter()
            .map(|t| {
                let mut tags = t.tags.clone();
                tags.sort();
                tags.dedup();
                let desc = if self.config.normalize_line_endings {
                    normalize_text_whitespace(&t.description)
                } else {
                    t.description.clone()
                };
                ToolSchemaSpec {
                    name: t.name.trim().to_owned(),
                    description: desc.trim().to_owned(),
                    parameters_schema: self.canonicalize_json_schema(&t.parameters_schema),
                    strict: t.strict,
                    deferrable: t.deferrable,
                    priority: t.priority,
                    tags,
                }
            })
            .collect();

        out.sort_by(|a, b| {
            let tier_a = self.config.partition_deferrable_tools_to_tail && a.deferrable;
            let tier_b = self.config.partition_deferrable_tools_to_tail && b.deferrable;
            tier_a.cmp(&tier_b).then_with(|| a.name.cmp(&b.name))
        });
        out.dedup_by(|a, b| a.name == b.name);
        out
    }

    /// Recursively canonicalizes a JSON Schema [`Value`], sorting object keys and `"required"` sets.
    pub fn canonicalize_json_schema(&self, value: &Value) -> Value {
        self.canonicalize_json_inner(value, None)
    }

    fn canonicalize_json_inner(&self, value: &Value, parent_key: Option<&str>) -> Value {
        match value {
            Value::Object(map) => {
                let mut sorted_keys: Vec<&String> = map.keys().collect();
                sorted_keys.sort();

                let mut canonical_map = Map::with_capacity(map.len());
                for key in sorted_keys {
                    if self.config.strip_volatile_schema_keys && is_volatile_schema_key(key) {
                        continue;
                    }
                    let child = &map[key];
                    let transformed = self.canonicalize_json_inner(child, Some(key.as_str()));
                    canonical_map.insert(key.clone(), transformed);
                }
                Value::Object(canonical_map)
            }
            Value::Array(items) => {
                let mut canonical_items: Vec<Value> = items
                    .iter()
                    .map(|v| self.canonicalize_json_inner(v, None))
                    .collect();

                // In JSON Schema, `"required": ["b", "a", "a"]` is order-independent set semantics.
                if parent_key == Some("required")
                    && canonical_items.iter().all(Value::is_string)
                {
                    canonical_items.sort_by(|a, b| {
                        a.as_str()
                            .unwrap_or_default()
                            .cmp(b.as_str().unwrap_or_default())
                    });
                    canonical_items.dedup();
                }
                Value::Array(canonical_items)
            }
            Value::String(s) => {
                if self.config.normalize_line_endings && s.contains('\r') {
                    Value::String(s.replace("\r\n", "\n"))
                } else {
                    Value::String(s.clone())
                }
            }
            other => other.clone(),
        }
    }

    /// Orders [`PinnedResource`] items strictly by `(StabilityTier, ContextSlotKind, uri, resource_id)`.
    pub fn canonicalize_resources(&self, resources: &[PinnedResource]) -> Vec<PinnedResource> {
        let mut out: Vec<PinnedResource> = resources
            .iter()
            .map(|r| {
                let content = if self.config.normalize_line_endings {
                    normalize_text_whitespace(&r.content)
                } else {
                    r.content.clone()
                };
                let compact_preview = r.compact_preview.as_ref().map(|p| {
                    if self.config.normalize_line_endings {
                        normalize_text_whitespace(p)
                    } else {
                        p.clone()
                    }
                });
                PinnedResource {
                    resource_id: r.resource_id.trim().to_owned(),
                    uri: r.uri.trim().to_owned(),
                    title: r.title.trim().to_owned(),
                    content,
                    slot_kind: r.slot_kind,
                    stability: r.stability,
                    priority: r.priority,
                    relevance_score: r.relevance_score.clamp(0.0, 1.0),
                    mandatory: r.mandatory,
                    compact_preview,
                }
            })
            .collect();

        out.sort_by(|a, b| {
            a.stability
                .cmp(&b.stability)
                .then_with(|| a.slot_kind.cmp(&b.slot_kind))
                .then_with(|| a.uri.cmp(&b.uri))
                .then_with(|| a.resource_id.cmp(&b.resource_id))
        });
        out
    }

    /// Verifies that a sequence of compiled segments never places a more stable static tier
    /// after an ephemeral turn segment (excluding trailing active turn prompt).
    pub fn validate_monotonic_stability(&self, segments: &[CompiledSegment]) -> Result<()> {
        let mut max_seen = StabilityTier::Immutable;
        for seg in segments {
            if seg.stability < max_seen {
                return Err(ContextEngineError::IntegrityViolation {
                    details: format!(
                        "segment `{}` ({:?}) appears after more volatile tier {:?}, breaking prefix stability invariant",
                        seg.segment_id, seg.stability, max_seen
                    ),
                });
            }
            max_seen = seg.stability;
        }
        Ok(())
    }

    /// Computes exact KV-cache prefix reuse and divergence root cause between two turns.
    pub fn diff_prefixes(
        &self,
        previous: &[CompiledSegment],
        current: &[CompiledSegment],
    ) -> PrefixDiffReport {
        let previous_total_tokens: usize = previous.iter().map(|s| s.token_count).sum();
        let current_total_tokens: usize = current.iter().map(|s| s.token_count).sum();

        let mut shared_segments = 0_usize;
        let mut shared_tokens = 0_usize;

        let common_len = previous.len().min(current.len());
        let mut first_mismatch: Option<(usize, &CompiledSegment)> = None;

        for idx in 0..common_len {
            if previous[idx].fingerprint == current[idx].fingerprint
                && previous[idx].slot_kind == current[idx].slot_kind
            {
                shared_segments += 1;
                shared_tokens += current[idx].token_count;
            } else {
                first_mismatch = Some((idx, &current[idx]));
                break;
            }
        }

        let invalidated_previous_tokens = previous_total_tokens.saturating_sub(shared_tokens);
        let newly_appended_tokens = current_total_tokens.saturating_sub(shared_tokens);
        let denom = previous_total_tokens.max(current_total_tokens);
        let prefix_reuse_ratio = if denom == 0 {
            1.0
        } else if previous_total_tokens == 0 {
            0.0
        } else {
            (shared_tokens as f64 / previous_total_tokens as f64).clamp(0.0, 1.0)
        };

        let cause = match first_mismatch {
            None => {
                if previous.len() == current.len() {
                    PrefixDivergenceCause::Identical
                } else if current.len() > previous.len() {
                    PrefixDivergenceCause::PureAppendExtension
                } else {
                    let tail_id = previous
                        .get(shared_segments)
                        .map_or_else(|| "truncated_tail".to_owned(), |s| s.segment_id.clone());
                    PrefixDivergenceCause::HistoryCompactedOrRewritten {
                        segment_id: tail_id,
                        diverged_at_segment_index: shared_segments,
                    }
                }
            }
            Some((idx, cur_seg)) => match cur_seg.slot_kind {
                ContextSlotKind::StaticInstructions => {
                    PrefixDivergenceCause::SystemInstructionMutated {
                        segment_id: cur_seg.segment_id.clone(),
                    }
                }
                ContextSlotKind::ToolSchemas => PrefixDivergenceCause::ToolSetMutated {
                    segment_id: cur_seg.segment_id.clone(),
                },
                ContextSlotKind::PinnedProjectContext => {
                    PrefixDivergenceCause::PinnedContextMutated {
                        segment_id: cur_seg.segment_id.clone(),
                    }
                }
                _ => PrefixDivergenceCause::HistoryCompactedOrRewritten {
                    segment_id: cur_seg.segment_id.clone(),
                    diverged_at_segment_index: idx,
                },
            },
        };

        PrefixDiffReport {
            previous_total_tokens,
            current_total_tokens,
            shared_prefix_segments: shared_segments,
            shared_prefix_tokens: shared_tokens,
            invalidated_previous_tokens,
            newly_appended_tokens,
            prefix_reuse_ratio,
            cause,
        }
    }
}

fn normalize_text_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for (idx, raw_line) in input.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let cleaned = raw_line.trim_end_matches(['\r', ' ', '\t']);
        out.push_str(cleaned);
    }
    out
}

fn is_volatile_schema_key(key: &str) -> bool {
    matches!(
        key,
        "$comment" | "x-generated-at" | "x-timestamp" | "x-request-id" | "generated_at"
    )
}

fn line_looks_like_ephemeral_status(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("current time")
        || lower.contains("current date")
        || lower.contains("now is")
        || lower.contains("utc")
        || lower.contains("generated at")
        || lower.contains("clock:")
}

fn line_looks_like_ephemeral_id(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("request_id")
        || lower.contains("request id")
        || lower.contains("trace_id")
        || lower.contains("invocation")
        || lower.contains("nonce")
}
