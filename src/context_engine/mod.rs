#![forbid(unsafe_code)]

//! Context Engineering, KV-Cache Prefix Optimizer, Adaptive Model Router & Structured Output Engine.
//!
//! This subsystem (`crate::context_engine`) transforms raw agent session transcripts, tool
//! registries, pinned project files, and retrieved memories into cache-aligned, budget-optimal
//! provider payloads:
//!
//! - [`types`]: Canonical message representations, stability tiers, provider KV-cache profiles,
//!   tool schema descriptors, and compiled context segment primitives.
//! - [`tokenizer`] & [`multimodal_tokens`]: Calibrated pure-Rust BPE + CJK/Unicode/Code/JSON
//!   token estimator with image tile geometry, framing overhead, and online EWMA calibration.
//! - [`canonicalizer`]: Deterministic prefix-stability canonicalizer that sorts JSON tool schemas,
//!   scrubs volatile timestamps/UUIDs from static headers, orders resources by stability tier,
//!   and locates exact token offsets of KV-cache prefix divergence across turns.
//! - [`knapsack`]: Multiple-choice dependency-aware priority knapsack slot allocator supporting
//!   full/preview/stub resolution variants and prefix-cache residency bonuses.
//! - [`offloader`] & [`artifact_outline`]: Content-addressed SHA-256 large tool-output offloader
//!   generating UTF-8 safe head/tail slices, diagnostic error grep highlights, and outlines.
//! - [`budget`]: Multi-watermark context budget controller with category caps and elastic waterfall
//!   quota borrowing.

use std::fmt;

use thiserror::Error;

pub mod artifact_outline;
pub mod budget;
pub mod cache_breakpoints;
pub mod cache_economics;
pub mod canonicalizer;
pub mod compaction;
pub mod compiler;
pub mod compiler_spans;
pub mod knapsack;
pub mod multimodal_tokens;
pub mod offloader;
pub mod provider_wire;
pub mod router;
pub mod structured_output;
pub mod tokenizer;
pub mod types;

pub use artifact_outline::{
    ArtifactContentKind, build_structural_outline, detect_content_kind, summarize_json_structure,
    summarize_unified_diff, truncate_utf8_chars,
};
pub use budget::{
    BudgetAllocationSummary, BudgetCategoryQuota, BudgetDiagnostics, ContextBudgetPolicy,
    WatermarkLevel, WatermarkThresholds,
};
pub use cache_breakpoints::{
    BreakpointPlan, BreakpointPlacement, CacheBreakpointConfig, CacheBreakpointPlanner,
    GeminiCacheSplitPlan,
};
pub use cache_economics::{
    ExpectedCacheEconomics, evaluate_explicit_economics, evaluate_implicit_economics,
    expected_span_savings, zero_cache_economics,
};
pub use canonicalizer::{
    CanonicalPrefixBundle, CanonicalizerConfig, ExtractedVolatileNote, PrefixCanonicalizer,
    PrefixDiffReport, PrefixDivergenceCause, ScrubbedSystemPrompt,
};
pub use compaction::{
    ActionUrgency, ArchivePointer, ArchiveVault, ArchivedSpanRecord, AtomicMessageSpan,
    AuditSeverity, AuditViolation, AuditViolationKind, BranchConflictReport, BranchFoldOutcome,
    BranchResolution, CompactionAuditReport, CompactionAuditor, CompactionOutcome,
    CompactionPolicy, CompactionPromptBuilder, CompactionTier, ConversationBranch, DecisionRecord,
    FileOpKind, GoalEntry, GoalStatus, GuardedCompactionDigest, HandoffBuilder, HandoffConfig,
    HydratedRecallPacket, LosslessCompactionEngine, MicroCompactConfig, MicroCompactStats,
    MicroCompactor, ModifiedFileEntry, MultiTierCompactor, NextActionItem, PromptSynthesizerConfig,
    RecallHydrator, RecallMode, RecallQuery, RecallQueryHit, RecalledSpanView,
    RehydratedHandoffSession, SessionBranchManager, SessionHandoffPacket, SessionStateExtractor,
    StructuredSessionState, ToolCallEdge, ToolIntegrityEnforcer, ToolIntegrityReport,
    ToolPairStatus, TranscriptRepairAction, TurnCoverageLedger, UnresolvedErrorRecord,
    UserConstraintRecord,
};
pub use compiler::{
    CompilationInput, CompilationOutput, CompilerConfig, CompilerSessionMetrics,
    ContextWindowCompiler, TurnUsageFeedback,
};
pub use knapsack::{
    AllocationDecision, AllocatorConfig, CandidateGroup, CandidateVariant, KnapsackAllocator,
    KnapsackSolution, VariantResolution,
};
pub use multimodal_tokens::{
    ImageTileGeometry, compute_image_tile_geometry, estimate_structured_message,
    estimate_structured_tool_schema,
};
pub use offloader::{
    ArtifactInspectSlice, ArtifactOffloadConfig, ArtifactOffloader, ArtifactQueryMatch,
    StoredArtifact,
};
pub use provider_wire::{
    AnthropicWirePayload, CompiledProviderPayload, DeepSeekWirePayload, GeminiWirePayload,
    OpenAiWirePayload, WireFormatter,
};
pub use router::{
    AdaptiveModelRouter, AdaptiveRouterConfig, CallTelemetrySample, CandidateScorer,
    CandidateScoringReport, CircuitState, ClassificationInput, ClassifierWeights,
    CounterfactualReplayReport, EndpointHealthRegistry, EndpointHealthSnapshot, FailoverChain,
    FailoverConfig, FailoverDecision, FailoverPlanner, FeatureContribution, HealthTrackerConfig,
    HedgeExecutionOutcome, HedgeTriggerPlan, HedgeWinner, HedgedRequestCoordinator, HedgingConfig,
    LatencySensitivity, Modality, ModelCapabilities, ModelCatalog, ModelEndpoint, ModelPricing,
    ModelTier, QueryClassification, QueryClassifier, ReasoningEffortLevel, RejectionReason,
    RoutedBackendResponse, RoutedExecutionResult, RoutedInferenceBackend, RoutedTurnRecord,
    RouterSummarySnapshot, RouterTelemetryLedger, RoutingConstraints, RoutingDecision,
    RoutingRequest, ScoredCandidate, ScoringWeights, SessionCacheAffinity, ThinkingBudgetConfig,
    ThinkingBudgetController, ThinkingDirective, ToolDepthHorizon, UpstreamFailureKind,
    are_fault_isolated, classify_http_status,
};
pub use structured_output::{
    AdditionalPropertiesRule, CoercerConfig, CoercionAction, CompiledSchema,
    ExtractedJsonCandidate, ExtractionSource, JsonRepairOutcome, JsonSchemaValidator,
    MalformedJsonRepairer, MarkdownJsonExtractor, PartialFieldPolicy, PartialJsonSnapshot,
    RepairAction, RetryFeedbackPacket, SanitizedStrictSchema, SchemaGuidedCoercer, SchemaNode,
    SchemaNodeId, SchemaPrimitiveType, StreamingJsonParser, StreamingStructuredDecoder,
    StrictSchemaSanitizer, StructuredOutputConfig, StructuredOutputEngine,
    StructuredOutputOutcome, ValidationFeedbackLoop, ValidationReport, ValidationViolation,
    escape_json_pointer_token, validate_string_format,
};
pub use tokenizer::{
    CalibratedTokenizer, CalibrationObservation, CalibrationParameters, ScriptTokenBreakdown,
    TokenEstimate, TokenizerFamily,
};
pub use types::{
    ArtifactHandleRef, CacheControlDirective, CacheTtl, CompiledSegment, ContentPart,
    ContextMessage, ContextRole, ContextSlotKind, ImageDetailLevel, PinnedResource,
    ProviderFamily, StabilityTier, ToolSchemaSpec,
};

/// Result alias for context engine operations.
pub type Result<T> = std::result::Result<T, ContextEngineError>;

/// Structured error classification for context compilation and optimization pipelines.
#[derive(Debug, Error)]
pub enum ContextEngineError {
    /// Mandatory reserved tokens exceed the target model's physical context window.
    #[error(
        "mandatory context reservation ({mandatory_tokens} tokens) exceeds available window ({window_tokens} tokens) for {model_id}"
    )]
    WindowCapacityExceeded {
        model_id: String,
        mandatory_tokens: usize,
        window_tokens: usize,
    },

    /// A budget or threshold configuration invariant was violated.
    #[error("invalid context budget policy: {reason}")]
    InvalidBudgetPolicy { reason: String },

    /// An offloaded artifact handle could not be found in the backing store.
    #[error("artifact handle not found: {artifact_id}")]
    ArtifactNotFound { artifact_id: String },

    /// Requested line or byte range for artifact inspection was invalid.
    #[error("invalid artifact slice range [{start}..{end}]: {reason}")]
    InvalidArtifactRange {
        start: usize,
        end: usize,
        reason: String,
    },

    /// Filesystem I/O failure while persisting or reading offloaded artifacts.
    #[error("artifact persistence I/O error at {path}: {source}")]
    ArtifactIo {
        path: String,
        #[source]
        source: std::io::Error,
    },

    /// JSON serialization or schema structural error during canonicalization or wire formatting.
    #[error("JSON canonicalization/serialization failure: {reason}")]
    SerializationError { reason: String },

    /// Regex compilation error in offloader grep query or volatile token scrubber.
    #[error("invalid pattern `{pattern}`: {reason}")]
    InvalidPattern { pattern: String, reason: String },

    /// Unpaired or structurally invalid message sequence encountered under strict mode.
    #[error("context structural integrity violation: {details}")]
    IntegrityViolation { details: String },
}

/// Compact hexadecimal SHA-256 fingerprint wrapper used to track prefix block identity.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize)]
pub struct DigestHex(String);

impl DigestHex {
    /// Creates a new normalized lowercase hex digest wrapper.
    pub fn new(hex: impl Into<String>) -> Self {
        Self(hex.into().to_ascii_lowercase())
    }

    /// Returns the full hex string representation.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns a human-readable 12-character short prefix of the digest.
    pub fn short(&self) -> &str {
        let end = self
            .0
            .char_indices()
            .nth(12)
            .map_or(self.0.len(), |(idx, _)| idx);
        &self.0[..end]
    }
}

impl fmt::Debug for DigestHex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DigestHex({})", self.short())
    }
}

impl fmt::Display for DigestHex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;

    #[test]
    fn calibrated_tokenizer_handles_bpe_cjk_emoji_and_online_calibration() {
        let mut tok = CalibratedTokenizer::new(TokenizerFamily::O200kBase);
        let english = tok.estimate_text("pub async fn compile_context_window(input: &str) -> Result<()>");
        assert!(english.raw_tokens >= 10 && english.raw_tokens <= 28);
        assert!(english.breakdown.ascii_word_tokens > 0);
        assert!(english.breakdown.punctuation_and_code_tokens > 0);

        // CJK + Japanese + Emoji mixed text should allocate CJK, Kana, and Emoji buckets cleanly
        let mixed = "上下文工程与KV缓存优化 🚀 テスト完了 123456";
        let o200k_est = tok.estimate_text_for_model(TokenizerFamily::O200kBase, "gpt-4.1", mixed);
        let cl100k_est = tok.estimate_text_for_model(TokenizerFamily::Cl100kBase, "gpt-4-0613", mixed);
        assert!(o200k_est.breakdown.cjk_ideograph_tokens >= 10);
        assert!(o200k_est.breakdown.kana_hangul_tokens >= 3);
        assert!(o200k_est.breakdown.emoji_symbol_tokens >= 1);
        assert_eq!(o200k_est.breakdown.numeric_tokens, 2); // "123456" -> two 3-digit BPE chunks
        // cl100k splits CJK into more byte tokens than o200k
        assert!(cl100k_est.raw_tokens > o200k_est.raw_tokens);

        // High-entropy hex digest should split far denser than prose words
        let hex_digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let hex_est = tok.estimate_text(hex_digest);
        assert!(hex_est.breakdown.high_entropy_literal_tokens >= 25);

        // Online EWMA calibration adapts toward actual provider prompt token count
        for _ in 0..8 {
            tok.observe_provider_usage(
                "claude-sonnet-4",
                CalibrationObservation {
                    predicted_raw_tokens: 1000,
                    provider_actual_tokens: 1120,
                },
            );
        }
        let cal = tok.calibration_for("claude-sonnet-4");
        assert!(cal.scale_factor > 1.05 && cal.scale_factor < 1.15);
        assert_eq!(cal.observations, 8);
    }

    #[test]
    fn multimodal_image_tiling_follows_provider_specs() {
        let low = compute_image_tile_geometry(
            ProviderFamily::OpenAi,
            1920,
            1080,
            ImageDetailLevel::Low,
        );
        assert_eq!(low.total_tokens, 85);

        // 1024x1024 high-detail scales shortest side to 768x768 -> 2x2 = 4 tiles -> 85 + 4*170 = 765
        let high = compute_image_tile_geometry(
            ProviderFamily::OpenAi,
            1024,
            1024,
            ImageDetailLevel::High,
        );
        assert_eq!(high.tiles_x, 2);
        assert_eq!(high.tiles_y, 2);
        assert_eq!(high.total_tokens, 765);

        let claude_img = compute_image_tile_geometry(
            ProviderFamily::Anthropic,
            3000,
            1500,
            ImageDetailLevel::Auto,
        );
        assert_eq!(claude_img.scaled_width, 1568);
        assert!(claude_img.total_tokens > 1500 && claude_img.total_tokens < 1800);
    }

    #[test]
    fn canonicalizer_stabilizes_system_prompt_and_sorts_tool_schemas() {
        let canon = PrefixCanonicalizer::default();

        let prompt_turn_1 = "You are Aumn-Agent.\nCurrent time: 2026-12-25T11:03:04Z\nRequest ID: 550e8400-e29b-41d4-a716-446655440000\nAlways write safe Rust.";
        let prompt_turn_2 = "You are Aumn-Agent.\r\nCurrent time: 2026-12-25T11:09:51Z\r\nRequest ID: 7c9e6679-7425-40de-944b-e07fc1f90ae7\r\nAlways write safe Rust.   ";

        let s1 = canon.scrub_system_instructions(prompt_turn_1);
        let s2 = canon.scrub_system_instructions(prompt_turn_2);
        assert_eq!(s1.stable_prefix_text, s2.stable_prefix_text);
        assert_eq!(s1.fingerprint, s2.fingerprint);
        assert_eq!(s1.extracted_notes.len(), 2);
        assert!(
            s2.render_volatile_tail_note()
                .expect("tail note")
                .contains("11:09:51Z")
        );

        let tool_b = ToolSchemaSpec {
            name: "zeta_mcp_query".to_owned(),
            description: "Deferred MCP tool".to_owned(),
            parameters_schema: json!({
                "type": "object",
                "$comment": "ephemeral build comment",
                "required": ["query", "limit", "query"],
                "properties": {
                    "query": {"type": "string"},
                    "limit": {"type": "integer"}
                }
            }),
            strict: true,
            deferrable: true,
            priority: 400,
            tags: vec!["search".to_owned(), "mcp".to_owned()],
        };
        let tool_a = ToolSchemaSpec {
            name: "bash_exec".to_owned(),
            description: "Core shell execution".to_owned(),
            parameters_schema: json!({
                "properties": {
                    "cmd": {"type": "string"},
                    "cwd": {"type": "string"}
                },
                "required": ["cwd", "cmd"],
                "type": "object",
                "x-generated-at": "2026-12-25T00:00:00Z"
            }),
            strict: true,
            deferrable: false,
            priority: 900,
            tags: vec!["core".to_owned()],
        };

        let bundle_1 = canon.canonicalize_bundle(prompt_turn_1, &[tool_b.clone(), tool_a.clone()], &[]);
        let bundle_2 = canon.canonicalize_bundle(prompt_turn_2, &[tool_a, tool_b], &[]);
        assert_eq!(bundle_1.tools_fingerprint, bundle_2.tools_fingerprint);
        assert_eq!(bundle_1.canonical_tools[0].name, "bash_exec");
        assert_eq!(bundle_1.canonical_tools[1].name, "zeta_mcp_query");
        assert_eq!(
            bundle_1.canonical_tools[0].parameters_schema["required"],
            json!(["cmd", "cwd"])
        );
        assert!(bundle_1.canonical_tools[0].parameters_schema.get("x-generated-at").is_none());
    }

    #[test]
    fn prefix_diff_detects_append_vs_mid_prefix_mutation() {
        let canon = PrefixCanonicalizer::default();
        let seg_sys = CompiledSegment {
            segment_id: "sys".to_owned(),
            slot_kind: ContextSlotKind::StaticInstructions,
            stability: StabilityTier::Immutable,
            fingerprint: CompiledSegment::compute_fingerprint(
                ContextSlotKind::StaticInstructions,
                "sys",
                "hello",
            ),
            token_count: 500,
            cumulative_tokens: 500,
            content_preview: "hello".to_owned(),
            variant_used: "full".to_owned(),
            source_turn_range: None,
            cache_directive: None,
        };
        let seg_tools = CompiledSegment {
            segment_id: "tools".to_owned(),
            slot_kind: ContextSlotKind::ToolSchemas,
            stability: StabilityTier::SessionPinned,
            fingerprint: CompiledSegment::compute_fingerprint(
                ContextSlotKind::ToolSchemas,
                "tools",
                "[t1]",
            ),
            token_count: 800,
            cumulative_tokens: 1300,
            content_preview: "[t1]".to_owned(),
            variant_used: "full".to_owned(),
            source_turn_range: None,
            cache_directive: None,
        };
        let seg_turn1 = CompiledSegment {
            segment_id: "t1".to_owned(),
            slot_kind: ContextSlotKind::ConversationHistory,
            stability: StabilityTier::Volatile,
            fingerprint: CompiledSegment::compute_fingerprint(
                ContextSlotKind::ConversationHistory,
                "t1",
                "hi",
            ),
            token_count: 200,
            cumulative_tokens: 1500,
            content_preview: "hi".to_owned(),
            variant_used: "full".to_owned(),
            source_turn_range: Some((1, 1)),
            cache_directive: None,
        };

        let prev = vec![seg_sys.clone(), seg_tools.clone()];
        let curr = vec![seg_sys.clone(), seg_tools, seg_turn1];
        canon.validate_monotonic_stability(&curr).expect("monotonic tiers");

        let append_diff = canon.diff_prefixes(&prev, &curr);
        assert_eq!(append_diff.cause, PrefixDivergenceCause::PureAppendExtension);
        assert_eq!(append_diff.shared_prefix_tokens, 1300);
        assert!((append_diff.prefix_reuse_ratio - 1.0).abs() < 1e-9);

        let mut mutated_tools = prev[1].clone();
        mutated_tools.fingerprint =
            CompiledSegment::compute_fingerprint(ContextSlotKind::ToolSchemas, "tools", "[t1,t2]");
        let bust_diff = canon.diff_prefixes(&prev, &[seg_sys, mutated_tools]);
        assert_eq!(
            bust_diff.cause,
            PrefixDivergenceCause::ToolSetMutated {
                segment_id: "tools".to_owned()
            }
        );
        assert_eq!(bust_diff.shared_prefix_tokens, 500);
        assert_eq!(bust_diff.invalidated_previous_tokens, 800);
    }

    #[test]
    fn offloader_extracts_diagnostics_preserves_utf8_and_supports_recall() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let cfg = ArtifactOffloadConfig {
            offload_threshold_bytes: 512,
            offload_threshold_tokens: 120,
            preview_head_lines: 3,
            preview_tail_lines: 2,
            max_chars_per_preview_line: 90,
            max_diagnostic_highlights: 5,
            max_inspect_slice_lines: 50,
            max_in_memory_store_bytes: 1024 * 1024,
            spill_directory: Some(temp_dir.path().to_path_buf()),
        };
        let mut offloader = ArtifactOffloader::new(cfg).expect("offloader");
        let tok = CalibratedTokenizer::default();

        let mut log_lines = Vec::new();
        for idx in 1..=60 {
            if idx == 28 {
                log_lines.push("error[E0308]: mismatched types in `src/context_engine/mod.rs:42` — 预期类型不匹配 🔥".to_owned());
            } else if idx == 41 {
                log_lines.push("thread 'tests::compile' panicked at 'assertion failed: budget > 0'".to_owned());
            } else {
                log_lines.push(format!("   Compiling crate_part_{idx} v0.1.0 (/workspace/模块_{idx})"));
            }
        }
        let giant_log = log_lines.join("\n");
        let mut msg = ContextMessage::tool_result(
            4,
            "call_cargo_1",
            Some("cargo_test".to_owned()),
            giant_log,
            true,
        );

        let count = offloader
            .offload_message_tool_results(&tok, ProviderFamily::Anthropic, "claude-sonnet-4", &mut msg)
            .expect("offload ok");
        assert_eq!(count, 1);
        assert!(offloader.total_tokens_saved() > 200);

        let ContentPart::ToolResult {
            offloaded: Some(handle),
            ..
        } = &msg.parts[0]
        else {
            panic!("expected offloaded handle");
        };
        assert_eq!(handle.content_kind, "diagnostic_build_log");
        assert_eq!(handle.diagnostic_highlights.len(), 2);
        assert!(handle.preview_text.contains("error[E0308]"));
        assert!(handle.preview_text.contains("panicked at"));

        let slice = offloader
            .inspect_line_range(&handle.artifact_id, 27, 30)
            .expect("inspect slice");
        assert_eq!(slice.start_line, 27);
        assert_eq!(slice.end_line, 30);
        assert!(slice.formatted_lines.contains("error[E0308]"));

        let matches = offloader
            .grep_artifact(&handle.artifact_id, r"E0308|panicked", 1, 10)
            .expect("grep");
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].line_number, 28);
        assert_eq!(matches[1].line_number, 41);
    }

    #[test]
    fn knapsack_allocator_packs_variants_and_enforces_mandatory_floor() {
        let allocator = KnapsackAllocator::default();
        let groups = vec![
            CandidateGroup {
                group_id: "sys_core".to_owned(),
                slot_kind: ContextSlotKind::StaticInstructions,
                stability: StabilityTier::Immutable,
                canonical_order: 0,
                priority: 1000,
                relevance_score: 1.0,
                age_turns: 0,
                mandatory: true,
                pinned: true,
                warm_in_prefix_cache: true,
                variants: vec![CandidateVariant::standard(VariantResolution::Full, 400, "sys_full")],
            },
            CandidateGroup {
                group_id: "big_file".to_owned(),
                slot_kind: ContextSlotKind::PinnedProjectContext,
                stability: StabilityTier::SessionPinned,
                canonical_order: 1,
                priority: 750,
                relevance_score: 0.9,
                age_turns: 0,
                mandatory: false,
                pinned: false,
                warm_in_prefix_cache: true,
                variants: vec![
                    CandidateVariant::standard(VariantResolution::Full, 900, "file_full"),
                    CandidateVariant::standard(VariantResolution::CompactPreview, 260, "file_preview"),
                    CandidateVariant::standard(VariantResolution::PointerStub, 60, "file_stub"),
                ],
            },
            CandidateGroup {
                group_id: "old_rag".to_owned(),
                slot_kind: ContextSlotKind::RetrievedMemory,
                stability: StabilityTier::Volatile,
                canonical_order: 2,
                priority: 300,
                relevance_score: 0.35,
                age_turns: 18,
                mandatory: false,
                pinned: false,
                warm_in_prefix_cache: false,
                variants: vec![CandidateVariant::standard(VariantResolution::Full, 500, "rag_full")],
            },
        ];

        // Budget 750 fits mandatory `sys_core` (400) + `big_file` CompactPreview (260) = 660 <= 750
        let sol = allocator.solve("claude-sonnet-4", 750, &groups).expect("solve ok");
        assert!(sol.total_allocated_tokens <= 750);
        assert_eq!(sol.decisions[0].selected_resolution, Some(VariantResolution::Full));
        assert_eq!(
            sol.decisions[1].selected_resolution,
            Some(VariantResolution::CompactPreview)
        );
        assert_eq!(sol.decisions[2].selected_resolution, None);

        // Budget 250 cannot fit mandatory 400-token system prompt
        let err = allocator
            .solve("claude-sonnet-4", 250, &groups)
            .expect_err("must fail capacity");
        assert!(matches!(err, ContextEngineError::WindowCapacityExceeded { .. }));
    }

    #[test]
    fn budget_policy_waterfalls_unused_quotas_and_flags_watermarks() {
        let policy = ContextBudgetPolicy::for_window(100_000, 8_000, 2_000);
        let usable = policy.usable_input_budget();
        assert_eq!(usable, 88_500);

        let mut demand = BTreeMap::new();
        demand.insert(ContextSlotKind::StaticInstructions, 2_000);
        demand.insert(ContextSlotKind::ConversationHistory, 68_000);
        demand.insert(ContextSlotKind::ActiveTurnInput, 4_000);

        let summary = policy.compute_category_ceilings(&demand).expect("ceilings");
        assert_eq!(
            summary.pre_allocation_watermark,
            WatermarkLevel::SoftCompactionRecommended
        );
        assert!(summary.recommended_compaction_free_tokens > 10_000);
        // ConversationHistory floor is 35% (~30,975), but because other categories are tiny,
        // elastic waterfall grants all 68,000 demanded tokens!
        assert_eq!(
            summary.category_ceilings[&ContextSlotKind::ConversationHistory],
            68_000
        );
    }
}
