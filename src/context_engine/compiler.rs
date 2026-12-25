//! End-to-End Stateful KV-Cache-Aware Context Window Compiler.
//!
//! Orchestrates the full context engineering pipeline across consecutive agent turns:
//! 1. Offloads oversized tool outputs into content-addressed SHA-256 artifact handles.
//! 2. Canonicalizes static system prompts, sorted tool JSON Schemas, and pinned project context.
//! 3. Groups conversation turns into atomic spans so `tool_use` and `tool_result` messages
//!    are never separated during budget allocation.
//! 4. Evaluates token footprints via [`CalibratedTokenizer`] and category ceilings via [`ContextBudgetPolicy`].
//! 5. Solves multi-resolution slot packing via [`KnapsackAllocator`] with prefix-cache residency boosts.
//! 6. Places optimal provider KV-cache breakpoints via [`CacheBreakpointPlanner`].
//! 7. Renders provider-native wire payloads via [`WireFormatter`] and tracks multi-turn cache reuse.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::budget::{BudgetAllocationSummary, BudgetDiagnostics, ContextBudgetPolicy};
use super::cache_breakpoints::{BreakpointPlan, CacheBreakpointConfig, CacheBreakpointPlanner};
use super::canonicalizer::{CanonicalizerConfig, PrefixCanonicalizer, PrefixDiffReport};
use super::compiler_spans::{
    AtomicTurnSpan, ResourceVariants, SegmentWireTarget, build_active_turn_message,
    group_into_atomic_turn_spans, preview_snippet,
};
use super::knapsack::{
    AllocatorConfig, CandidateGroup, CandidateVariant, KnapsackAllocator, KnapsackSolution,
    VariantResolution,
};
use super::offloader::{ArtifactOffloadConfig, ArtifactOffloader};
use super::provider_wire::{CompiledProviderPayload, WireFormatter};
use super::tokenizer::{CalibratedTokenizer, CalibrationObservation, TokenizerFamily};
use super::types::{
    CacheControlDirective, CompiledSegment, ContextMessage, ContextRole, ContextSlotKind,
    PinnedResource, ProviderFamily, StabilityTier, ToolSchemaSpec,
};
use super::{DigestHex, Result};

/// Unified configuration for [`ContextWindowCompiler`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompilerConfig {
    pub provider: ProviderFamily,
    pub model_id: String,
    pub budget_policy: ContextBudgetPolicy,
    pub canonicalizer: CanonicalizerConfig,
    pub allocator: AllocatorConfig,
    pub breakpoints: CacheBreakpointConfig,
    pub offloader: ArtifactOffloadConfig,
    /// Number of most recent atomic turn spans protected as mandatory against discretionary eviction.
    pub protected_recent_turn_spans: usize,
}

impl Default for CompilerConfig {
    fn default() -> Self {
        Self {
            provider: ProviderFamily::Anthropic,
            model_id: "claude-sonnet-4-20250514".to_owned(),
            budget_policy: ContextBudgetPolicy::default(),
            canonicalizer: CanonicalizerConfig::default(),
            allocator: AllocatorConfig::default(),
            breakpoints: CacheBreakpointConfig::default(),
            offloader: ArtifactOffloadConfig::default(),
            protected_recent_turn_spans: 4,
        }
    }
}

/// Raw inputs supplied to [`ContextWindowCompiler::compile_turn`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompilationInput {
    pub system_instructions: String,
    pub tools: Vec<ToolSchemaSpec>,
    pub pinned_resources: Vec<PinnedResource>,
    pub session_summary: Option<String>,
    pub history: Vec<ContextMessage>,
    pub active_user_turn: Option<ContextMessage>,
}

/// Complete compiled context window, wire payload, and telemetry for a single LLM turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompilationOutput {
    pub turn_number: u64,
    pub provider: ProviderFamily,
    pub model_id: String,
    pub segments: Vec<CompiledSegment>,
    pub selected_tools: Vec<ToolSchemaSpec>,
    pub selected_messages: Vec<ContextMessage>,
    pub knapsack_solution: KnapsackSolution,
    pub budget_summary: BudgetAllocationSummary,
    pub budget_diagnostics: BudgetDiagnostics,
    pub breakpoint_plan: BreakpointPlan,
    pub prefix_diff: Option<PrefixDiffReport>,
    pub offloaded_this_turn: usize,
    pub wire_payload: CompiledProviderPayload,
}

/// Provider usage telemetry fed back after an API response completes to calibrate token estimation
/// and record actual cache hit savings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnUsageFeedback {
    pub provider_prompt_tokens: usize,
    pub provider_cache_read_tokens: usize,
    pub provider_cache_write_tokens: usize,
    pub provider_output_tokens: usize,
}

/// Cumulative session-wide performance metrics tracked by [`ContextWindowCompiler`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CompilerSessionMetrics {
    pub compiled_turns: u64,
    pub cumulative_compiled_input_tokens: u64,
    pub cumulative_shared_prefix_tokens: u64,
    pub cumulative_provider_cache_read_tokens: u64,
    pub cumulative_provider_cache_write_tokens: u64,
    pub cumulative_offloaded_payloads: u64,
    pub cumulative_offloaded_tokens_saved: u64,
    pub prefix_invalidation_events: u64,
}

impl CompilerSessionMetrics {
    /// Observed theoretical prefix token reuse ratio across multi-turn compilations.
    pub fn theoretical_prefix_hit_ratio(&self) -> f64 {
        if self.cumulative_compiled_input_tokens == 0 {
            0.0
        } else {
            (self.cumulative_shared_prefix_tokens as f64
                / self.cumulative_compiled_input_tokens as f64)
                .clamp(0.0, 1.0)
        }
    }
}

/// Stateful multi-turn context window compiler maintaining artifact handles, prefix digests,
/// and online BPE calibration parameters across turns.
#[derive(Debug, Clone)]
pub struct ContextWindowCompiler {
    config: CompilerConfig,
    tokenizer: CalibratedTokenizer,
    canonicalizer: PrefixCanonicalizer,
    allocator: KnapsackAllocator,
    breakpoint_planner: CacheBreakpointPlanner,
    offloader: ArtifactOffloader,
    wire_formatter: WireFormatter,
    previous_segments: Vec<CompiledSegment>,
    warm_fingerprints: BTreeSet<DigestHex>,
    last_predicted_raw_tokens: usize,
    metrics: CompilerSessionMetrics,
}

impl ContextWindowCompiler {
    /// Initializes a new stateful [`ContextWindowCompiler`].
    pub fn new(config: CompilerConfig) -> Result<Self> {
        config.budget_policy.validate()?;
        let family = TokenizerFamily::infer(config.provider, &config.model_id);
        let tokenizer = CalibratedTokenizer::new(family);
        let canonicalizer = PrefixCanonicalizer::new(config.canonicalizer.clone())?;
        let allocator = KnapsackAllocator::new(config.allocator.clone());
        let breakpoint_planner = CacheBreakpointPlanner::new(config.breakpoints.clone());
        let offloader = ArtifactOffloader::new(config.offloader.clone())?;

        Ok(Self {
            config,
            tokenizer,
            canonicalizer,
            allocator,
            breakpoint_planner,
            offloader,
            wire_formatter: WireFormatter,
            previous_segments: Vec::new(),
            warm_fingerprints: BTreeSet::new(),
            last_predicted_raw_tokens: 0,
            metrics: CompilerSessionMetrics::default(),
        })
    }

    /// Borrows the underlying [`ArtifactOffloader`] for paginated line inspection or regex grep.
    pub const fn offloader(&self) -> &ArtifactOffloader {
        &self.offloader
    }

    /// Borrows the active [`CalibratedTokenizer`].
    pub const fn tokenizer(&self) -> &CalibratedTokenizer {
        &self.tokenizer
    }

    /// Borrows cumulative [`CompilerSessionMetrics`].
    pub const fn metrics(&self) -> &CompilerSessionMetrics {
        &self.metrics
    }

    /// Updates target `(provider, model_id)` mid-session (e.g., when routed by adaptive model router).
    pub fn switch_target_model(&mut self, provider: ProviderFamily, model_id: impl Into<String>) {
        let new_model = model_id.into();
        if self.config.provider != provider || self.config.model_id != new_model {
            self.config.provider = provider;
            self.config.model_id = new_model;
            self.warm_fingerprints.clear();
        }
    }

    /// Records actual provider token usage after a turn completes to refine online tokenizer scale/bias.
    pub fn record_turn_usage_feedback(&mut self, feedback: TurnUsageFeedback) {
        if self.last_predicted_raw_tokens > 0 {
            self.tokenizer.observe_provider_usage(
                &self.config.model_id,
                CalibrationObservation {
                    predicted_raw_tokens: self.last_predicted_raw_tokens,
                    provider_actual_tokens: feedback.provider_prompt_tokens,
                },
            );
        }
        self.metrics.cumulative_provider_cache_read_tokens +=
            feedback.provider_cache_read_tokens as u64;
        self.metrics.cumulative_provider_cache_write_tokens +=
            feedback.provider_cache_write_tokens as u64;
    }

    /// Compiles a complete turn context window into a cache-aligned [`CompilationOutput`].
    pub fn compile_turn(&mut self, mut input: CompilationInput) -> Result<CompilationOutput> {
        let provider = self.config.provider;
        let model_id = self.config.model_id.clone();
        let family = TokenizerFamily::infer(provider, &model_id);

        // Step 1: Offload oversized tool results in history and active turn.
        let mut offloaded_this_turn = 0_usize;
        for msg in &mut input.history {
            offloaded_this_turn += self.offloader.offload_message_tool_results(
                &self.tokenizer,
                provider,
                &model_id,
                msg,
            )?;
        }
        if let Some(active) = &mut input.active_user_turn {
            offloaded_this_turn += self.offloader.offload_message_tool_results(
                &self.tokenizer,
                provider,
                &model_id,
                active,
            )?;
        }

        // Step 2: Canonicalize static instructions, tool schemas, and pinned/memory resources.
        let bundle = self.canonicalizer.canonicalize_bundle(
            &input.system_instructions,
            &input.tools,
            &input.pinned_resources,
        );

        // Step 3: Partition conversation history into atomic tool-pair spans so tool_use and
        // tool_result are always allocated or evicted together.
        let atomic_spans = group_into_atomic_turn_spans(&input.history);

        // Step 4: Build MCKP candidate groups in strict monotonic stability order:
        // [0] StaticInstructions (Immutable)
        // [1] ToolSchemas (SessionPinned)
        // [2] PinnedProjectContext (SessionPinned / SemiStable)
        // [3] SessionSummary (SemiStable)
        // [4] RetrievedMemory (Volatile)
        // [5] ConversationHistory atomic spans (Volatile)
        // [6] ActiveTurnInput + scrubbed volatile metadata note (Ephemeral)
        let mut groups: Vec<CandidateGroup> = Vec::new();
        let mut raw_demand: BTreeMap<ContextSlotKind, usize> = BTreeMap::new();
        let mut raw_uncalibrated_sum = family.request_priming_tokens();
        let mut order_seq = 0_usize;

        // 4a. Static System Instructions
        if !bundle.system_prompt.stable_prefix_text.is_empty() {
            let est = self.tokenizer.estimate_text_for_model(
                family,
                &model_id,
                &bundle.system_prompt.stable_prefix_text,
            );
            raw_uncalibrated_sum += est.raw_tokens;
            let cost = est.calibrated_tokens.max(1);
            *raw_demand
                .entry(ContextSlotKind::StaticInstructions)
                .or_insert(0) += cost;
            groups.push(CandidateGroup {
                group_id: "sys_static".to_owned(),
                slot_kind: ContextSlotKind::StaticInstructions,
                stability: StabilityTier::Immutable,
                canonical_order: next_order(&mut order_seq),
                priority: 1000,
                relevance_score: 1.0,
                age_turns: 0,
                mandatory: true,
                pinned: true,
                warm_in_prefix_cache: self
                    .warm_fingerprints
                    .contains(&bundle.system_prompt.fingerprint),
                variants: vec![CandidateVariant::standard(
                    VariantResolution::Full,
                    cost,
                    "sys_static",
                )],
            });
        }

        // 4b. Tool Schemas (core mandatory vs deferrable optional)
        let mut tool_lookup: BTreeMap<String, (ToolSchemaSpec, DigestHex, usize)> = BTreeMap::new();
        for tool in &bundle.canonical_tools {
            let est = self.tokenizer.estimate_tool_schema(provider, &model_id, tool);
            raw_uncalibrated_sum += est.raw_tokens;
            let cost = est.calibrated_tokens.max(1);
            *raw_demand.entry(ContextSlotKind::ToolSchemas).or_insert(0) += cost;
            let body = serde_json::to_string(tool).unwrap_or_default();
            let fp = CompiledSegment::compute_fingerprint(
                ContextSlotKind::ToolSchemas,
                &tool.name,
                &body,
            );
            let gid = format!("tool:{}", tool.name);
            groups.push(CandidateGroup {
                group_id: gid.clone(),
                slot_kind: ContextSlotKind::ToolSchemas,
                stability: StabilityTier::SessionPinned,
                canonical_order: next_order(&mut order_seq),
                priority: tool.priority,
                relevance_score: if tool.deferrable { 0.55 } else { 1.0 },
                age_turns: 0,
                mandatory: !tool.deferrable,
                pinned: !tool.deferrable,
                warm_in_prefix_cache: self.warm_fingerprints.contains(&fp),
                variants: vec![CandidateVariant::standard(VariantResolution::Full, cost, &gid)],
            });
            tool_lookup.insert(gid, (tool.clone(), fp, cost));
        }

        // 4c. Pinned Project Resources (non-Volatile/non-RetrievedMemory first for prefix stability)
        let mut resource_lookup: BTreeMap<String, ResourceVariants> = BTreeMap::new();
        let (pinned_res, rag_res): (Vec<&PinnedResource>, Vec<&PinnedResource>) = bundle
            .ordered_resources
            .iter()
            .partition(|r| r.slot_kind != ContextSlotKind::RetrievedMemory);

        for res in pinned_res {
            self.push_resource_candidate(
                family,
                &model_id,
                res,
                &mut order_seq,
                &mut raw_uncalibrated_sum,
                &mut raw_demand,
                &mut groups,
                &mut resource_lookup,
            );
        }

        // 4d. Session Compaction Summary (SemiStable)
        let mut summary_text_and_fp: Option<(String, DigestHex)> = None;
        if let Some(summary) = &input.session_summary {
            let trimmed = summary.trim();
            if !trimmed.is_empty() {
                let est = self
                    .tokenizer
                    .estimate_text_for_model(family, &model_id, trimmed);
                raw_uncalibrated_sum += est.raw_tokens;
                let cost = est.calibrated_tokens.max(1);
                *raw_demand
                    .entry(ContextSlotKind::SessionSummary)
                    .or_insert(0) += cost;
                let fp = CompiledSegment::compute_fingerprint(
                    ContextSlotKind::SessionSummary,
                    "session_summary",
                    trimmed,
                );
                groups.push(CandidateGroup {
                    group_id: "session_summary".to_owned(),
                    slot_kind: ContextSlotKind::SessionSummary,
                    stability: StabilityTier::SemiStable,
                    canonical_order: next_order(&mut order_seq),
                    priority: 940,
                    relevance_score: 0.95,
                    age_turns: 0,
                    mandatory: true,
                    pinned: true,
                    warm_in_prefix_cache: self.warm_fingerprints.contains(&fp),
                    variants: vec![CandidateVariant::standard(
                        VariantResolution::Full,
                        cost,
                        "session_summary",
                    )],
                });
                summary_text_and_fp = Some((trimmed.to_owned(), fp));
            }
        }

        // 4e. Retrieved Memory / RAG Resources (Volatile)
        for res in rag_res {
            self.push_resource_candidate(
                family,
                &model_id,
                res,
                &mut order_seq,
                &mut raw_uncalibrated_sum,
                &mut raw_demand,
                &mut groups,
                &mut resource_lookup,
            );
        }

        // 4f. Atomic Conversation History Spans (Volatile)
        let total_spans = atomic_spans.len();
        let mut span_lookup: BTreeMap<String, (AtomicTurnSpan, DigestHex)> = BTreeMap::new();
        for (span_idx, span) in atomic_spans.into_iter().enumerate() {
            let mut full_tokens = 0_usize;
            let mut concat_for_fp = String::new();
            for m in &span.messages {
                let est = self.tokenizer.estimate_message(provider, &model_id, m);
                raw_uncalibrated_sum += est.raw_tokens;
                full_tokens += est.calibrated_tokens.max(1);
                concat_for_fp.push_str(&m.message_id);
                concat_for_fp.push(':');
                concat_for_fp.push_str(&m.flattened_text());
                concat_for_fp.push('\x1e');
            }
            *raw_demand
                .entry(ContextSlotKind::ConversationHistory)
                .or_insert(0) += full_tokens;

            let fp = CompiledSegment::compute_fingerprint(
                ContextSlotKind::ConversationHistory,
                &span.span_id,
                &concat_for_fp,
            );
            let age_spans = total_spans.saturating_sub(span_idx + 1);
            let is_recent_protected = age_spans < self.config.protected_recent_turn_spans;
            let any_pinned = span.messages.iter().any(|m| m.pinned);
            let max_rel = span
                .messages
                .iter()
                .map(|m| m.relevance_score)
                .fold(0.5_f64, f64::max);

            let mut variants = vec![CandidateVariant::standard(
                VariantResolution::Full,
                full_tokens,
                format!("{}:full", span.span_id),
            )];
            // Allow older multi-hundred-token spans without active tool calls to degrade to a stub line if tight.
            if !is_recent_protected && !any_pinned && !span.contains_tool_pair && full_tokens > 160 {
                let stub_tokens = 36.min(full_tokens / 2);
                variants.push(CandidateVariant::standard(
                    VariantResolution::PointerStub,
                    stub_tokens,
                    format!("{}:stub", span.span_id),
                ));
            }

            let gid = format!("hist:{}", span.span_id);
            groups.push(CandidateGroup {
                group_id: gid.clone(),
                slot_kind: ContextSlotKind::ConversationHistory,
                stability: StabilityTier::Volatile,
                canonical_order: next_order(&mut order_seq),
                priority: if is_recent_protected { 920 } else { 540 },
                relevance_score: max_rel,
                age_turns: age_spans,
                mandatory: is_recent_protected || any_pinned,
                pinned: any_pinned,
                warm_in_prefix_cache: self.warm_fingerprints.contains(&fp),
                variants,
            });
            span_lookup.insert(gid, (span, fp));
        }

        // 4g. Active User Turn + Extracted Volatile Runtime Footer (Ephemeral tail)
        let volatile_tail_note = bundle.system_prompt.render_volatile_tail_note();
        let active_message_final = build_active_turn_message(
            input.active_user_turn,
            volatile_tail_note.as_deref(),
            input.history.len(),
        );
        let mut active_fp_and_msg: Option<(ContextMessage, DigestHex)> = None;
        if let Some(active_msg) = active_message_final {
            let est = self
                .tokenizer
                .estimate_message(provider, &model_id, &active_msg);
            raw_uncalibrated_sum += est.raw_tokens;
            let cost = est.calibrated_tokens.max(1);
            *raw_demand
                .entry(ContextSlotKind::ActiveTurnInput)
                .or_insert(0) += cost;
            let fp = CompiledSegment::compute_fingerprint(
                ContextSlotKind::ActiveTurnInput,
                &active_msg.message_id,
                &active_msg.flattened_text(),
            );
            groups.push(CandidateGroup {
                group_id: "active_turn".to_owned(),
                slot_kind: ContextSlotKind::ActiveTurnInput,
                stability: StabilityTier::Ephemeral,
                canonical_order: next_order(&mut order_seq),
                priority: 1000,
                relevance_score: 1.0,
                age_turns: 0,
                mandatory: true,
                pinned: true,
                warm_in_prefix_cache: false,
                variants: vec![CandidateVariant::standard(
                    VariantResolution::Full,
                    cost,
                    "active_turn",
                )],
            });
            active_fp_and_msg = Some((active_msg, fp));
        }

        // Step 5: Compute budget summary & solve MCKP allocation.
        let budget_summary = self
            .config
            .budget_policy
            .compute_category_ceilings(&raw_demand)?;
        let knapsack_solution = self.allocator.solve(
            &model_id,
            budget_summary.usable_input_budget,
            &groups,
        )?;

        // Step 6: Materialize selected segments, tools, system blocks, and messages.
        let mut segments: Vec<CompiledSegment> = Vec::new();
        let mut selected_tools: Vec<ToolSchemaSpec> = Vec::new();
        let mut selected_messages: Vec<ContextMessage> = Vec::new();
        // Track mapping from segment index -> wire target so breakpoint directives propagate accurately!
        let mut segment_targets: Vec<SegmentWireTarget> = Vec::new();
        let mut system_blocks_raw: Vec<String> = Vec::new();
        let mut running_tokens = 0_usize;

        for decision in &knapsack_solution.decisions {
            let Some(resolution) = decision.selected_resolution else {
                continue;
            };
            running_tokens += decision.allocated_tokens;

            if decision.group_id == "sys_static" {
                let sys_idx = system_blocks_raw.len();
                system_blocks_raw.push(bundle.system_prompt.stable_prefix_text.clone());
                segment_targets.push(SegmentWireTarget::SystemBlock(sys_idx));
                segments.push(CompiledSegment {
                    segment_id: decision.group_id.clone(),
                    slot_kind: ContextSlotKind::StaticInstructions,
                    stability: StabilityTier::Immutable,
                    fingerprint: bundle.system_prompt.fingerprint.clone(),
                    token_count: decision.allocated_tokens,
                    cumulative_tokens: running_tokens,
                    content_preview: preview_snippet(&bundle.system_prompt.stable_prefix_text),
                    variant_used: resolution.as_str().to_owned(),
                    source_turn_range: None,
                    cache_directive: None,
                });
            } else if decision.group_id.starts_with("tool:") {
                if let Some((tool, fp, _)) = tool_lookup.get(&decision.group_id) {
                    selected_tools.push(tool.clone());
                    segment_targets.push(SegmentWireTarget::ToolBlock);
                    segments.push(CompiledSegment {
                        segment_id: decision.group_id.clone(),
                        slot_kind: ContextSlotKind::ToolSchemas,
                        stability: StabilityTier::SessionPinned,
                        fingerprint: fp.clone(),
                        token_count: decision.allocated_tokens,
                        cumulative_tokens: running_tokens,
                        content_preview: tool.name.clone(),
                        variant_used: resolution.as_str().to_owned(),
                        source_turn_range: None,
                        cache_directive: None,
                    });
                }
            } else if decision.group_id.starts_with("res:") {
                if let Some(rv) = resource_lookup.get(&decision.group_id) {
                    let rendered = rv.render(resolution);
                    let fp = CompiledSegment::compute_fingerprint(
                        rv.resource.slot_kind,
                        &rv.resource.resource_id,
                        &rendered,
                    );
                    let sys_idx = system_blocks_raw.len();
                    system_blocks_raw.push(rendered.clone());
                    segment_targets.push(SegmentWireTarget::SystemBlock(sys_idx));
                    segments.push(CompiledSegment {
                        segment_id: decision.group_id.clone(),
                        slot_kind: rv.resource.slot_kind,
                        stability: rv.resource.stability,
                        fingerprint: fp,
                        token_count: decision.allocated_tokens,
                        cumulative_tokens: running_tokens,
                        content_preview: preview_snippet(&rendered),
                        variant_used: resolution.as_str().to_owned(),
                        source_turn_range: None,
                        cache_directive: None,
                    });
                }
            } else if decision.group_id == "session_summary" {
                if let Some((ref text, ref fp)) = summary_text_and_fp {
                    let formatted = format!("<session_compaction_summary>\n{text}\n</session_compaction_summary>");
                    let sys_idx = system_blocks_raw.len();
                    system_blocks_raw.push(formatted);
                    segment_targets.push(SegmentWireTarget::SystemBlock(sys_idx));
                    segments.push(CompiledSegment {
                        segment_id: decision.group_id.clone(),
                        slot_kind: ContextSlotKind::SessionSummary,
                        stability: StabilityTier::SemiStable,
                        fingerprint: fp.clone(),
                        token_count: decision.allocated_tokens,
                        cumulative_tokens: running_tokens,
                        content_preview: preview_snippet(text),
                        variant_used: resolution.as_str().to_owned(),
                        source_turn_range: None,
                        cache_directive: None,
                    });
                }
            } else if decision.group_id.starts_with("hist:") {
                if let Some((span, fp)) = span_lookup.get(&decision.group_id) {
                    let first_t = span.start_turn;
                    let last_t = span.end_turn;
                    let msg_end_idx = if resolution == VariantResolution::Full {
                        selected_messages.extend(span.messages.clone());
                        selected_messages.len().saturating_sub(1)
                    } else {
                        let stub_msg = ContextMessage::plain(
                            format!("stub_{}", span.span_id),
                            first_t,
                            ContextRole::User,
                            format!(
                                "[Elided turn span {first_t}..={last_t} ({} messages) under budget pressure]",
                                span.messages.len()
                            ),
                        );
                        selected_messages.push(stub_msg);
                        selected_messages.len() - 1
                    };
                    segment_targets.push(SegmentWireTarget::MessageIndex(msg_end_idx));
                    segments.push(CompiledSegment {
                        segment_id: decision.group_id.clone(),
                        slot_kind: ContextSlotKind::ConversationHistory,
                        stability: StabilityTier::Volatile,
                        fingerprint: fp.clone(),
                        token_count: decision.allocated_tokens,
                        cumulative_tokens: running_tokens,
                        content_preview: format!("turns {first_t}..={last_t}"),
                        variant_used: resolution.as_str().to_owned(),
                        source_turn_range: Some((first_t, last_t)),
                        cache_directive: None,
                    });
                }
            } else if decision.group_id == "active_turn" {
                if let Some((ref msg, ref fp)) = active_fp_and_msg {
                    selected_messages.push(msg.clone());
                    let msg_idx = selected_messages.len() - 1;
                    segment_targets.push(SegmentWireTarget::MessageIndex(msg_idx));
                    segments.push(CompiledSegment {
                        segment_id: decision.group_id.clone(),
                        slot_kind: ContextSlotKind::ActiveTurnInput,
                        stability: StabilityTier::Ephemeral,
                        fingerprint: fp.clone(),
                        token_count: decision.allocated_tokens,
                        cumulative_tokens: running_tokens,
                        content_preview: preview_snippet(&msg.flattened_text()),
                        variant_used: resolution.as_str().to_owned(),
                        source_turn_range: Some((msg.turn_index, msg.turn_index)),
                        cache_directive: None,
                    });
                }
            }
        }

        self.canonicalizer.validate_monotonic_stability(&segments)?;

        // Step 7: Optimize KV-cache breakpoints and propagate directives onto wire components.
        let breakpoint_plan =
            self.breakpoint_planner
                .plan_and_annotate(provider, &model_id, &mut segments);

        let mut system_blocks_annotated: Vec<(String, Option<CacheControlDirective>)> =
            system_blocks_raw.into_iter().map(|s| (s, None)).collect();
        let mut tools_breakpoint: Option<CacheControlDirective> = None;

        for (seg_idx, seg) in segments.iter().enumerate() {
            let Some(dir) = &seg.cache_directive else {
                continue;
            };
            match segment_targets[seg_idx] {
                SegmentWireTarget::SystemBlock(b_idx) => {
                    if let Some(slot) = system_blocks_annotated.get_mut(b_idx) {
                        slot.1 = Some(dir.clone());
                    }
                }
                SegmentWireTarget::ToolBlock => {
                    tools_breakpoint = Some(dir.clone());
                }
                SegmentWireTarget::MessageIndex(m_idx) => {
                    if let Some(m) = selected_messages.get_mut(m_idx) {
                        m.cache_control = Some(dir.clone());
                    }
                }
            }
        }

        let budget_diagnostics = self
            .config
            .budget_policy
            .diagnose_compiled_segments(&segments);

        // Step 8: Diff against previous turn to measure prefix reuse & update stateful session metrics.
        let prefix_diff = if self.previous_segments.is_empty() {
            None
        } else {
            Some(
                self.canonicalizer
                    .diff_prefixes(&self.previous_segments, &segments),
            )
        };

        self.metrics.compiled_turns += 1;
        self.metrics.cumulative_compiled_input_tokens +=
            budget_diagnostics.compiled_input_tokens as u64;
        if let Some(diff) = &prefix_diff {
            self.metrics.cumulative_shared_prefix_tokens += diff.shared_prefix_tokens as u64;
            if diff.invalidated_previous_tokens > 0 {
                self.metrics.prefix_invalidation_events += 1;
            }
        }
        self.metrics.cumulative_offloaded_payloads = self.offloader.total_offloaded_count();
        self.metrics.cumulative_offloaded_tokens_saved = self.offloader.total_tokens_saved();

        self.warm_fingerprints = segments.iter().map(|s| s.fingerprint.clone()).collect();
        self.previous_segments = segments.clone();
        self.last_predicted_raw_tokens = raw_uncalibrated_sum;

        let wire_payload = self.wire_formatter.format(
            &model_id,
            &system_blocks_annotated,
            &selected_tools,
            tools_breakpoint.as_ref(),
            &selected_messages,
            &breakpoint_plan,
        );

        Ok(CompilationOutput {
            turn_number: self.metrics.compiled_turns,
            provider,
            model_id,
            segments,
            selected_tools,
            selected_messages,
            knapsack_solution,
            budget_summary,
            budget_diagnostics,
            breakpoint_plan,
            prefix_diff,
            offloaded_this_turn,
            wire_payload,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn push_resource_candidate(
        &self,
        family: TokenizerFamily,
        model_id: &str,
        res: &PinnedResource,
        order_seq: &mut usize,
        raw_uncalibrated_sum: &mut usize,
        raw_demand: &mut BTreeMap<ContextSlotKind, usize>,
        groups: &mut Vec<CandidateGroup>,
        lookup: &mut BTreeMap<String, ResourceVariants>,
    ) {
        let full_body = format!("### {} ({})\n{}", res.title, res.uri, res.content);
        let full_est = self
            .tokenizer
            .estimate_text_for_model(family, model_id, &full_body);
        *raw_uncalibrated_sum += full_est.raw_tokens;
        let full_cost = full_est.calibrated_tokens.max(1);
        *raw_demand.entry(res.slot_kind).or_insert(0) += full_cost;

        let fp = CompiledSegment::compute_fingerprint(res.slot_kind, &res.resource_id, &full_body);
        let gid = format!("res:{}", res.resource_id);
        let mut variants = vec![CandidateVariant::standard(
            VariantResolution::Full,
            full_cost,
            format!("{gid}:full"),
        )];

        let preview_body = res.compact_preview.as_ref().map(|p| {
            format!("### {} ({}) [preview]\n{p}", res.title, res.uri)
        });
        if let Some(ref p_text) = preview_body {
            let p_cost = self
                .tokenizer
                .estimate_text_for_model(family, model_id, p_text)
                .calibrated_tokens
                .max(1);
            if p_cost < full_cost {
                variants.push(CandidateVariant::standard(
                    VariantResolution::CompactPreview,
                    p_cost,
                    format!("{gid}:preview"),
                ));
            }
        }
        let stub_body = format!(
            "### {} ({}) [pointer stub — {} bytes omitted]",
            res.title,
            res.uri,
            res.content.len()
        );
        let stub_cost = self
            .tokenizer
            .estimate_text_for_model(family, model_id, &stub_body)
            .calibrated_tokens
            .max(1);
        if !res.mandatory && stub_cost < full_cost {
            variants.push(CandidateVariant::standard(
                VariantResolution::PointerStub,
                stub_cost,
                format!("{gid}:stub"),
            ));
        }

        groups.push(CandidateGroup {
            group_id: gid.clone(),
            slot_kind: res.slot_kind,
            stability: res.stability,
            canonical_order: next_order(order_seq),
            priority: res.priority,
            relevance_score: res.relevance_score,
            age_turns: 0,
            mandatory: res.mandatory,
            pinned: res.mandatory,
            warm_in_prefix_cache: self.warm_fingerprints.contains(&fp),
            variants,
        });
        lookup.insert(
            gid,
            ResourceVariants {
                resource: res.clone(),
                full_body,
                preview_body,
                stub_body,
            },
        );
    }
}

const fn next_order(counter: &mut usize) -> usize {
    let cur = *counter;
    *counter += 1;
    cur
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::context_engine::canonicalizer::PrefixDivergenceCause;
    use crate::context_engine::types::{CacheTtl, ContentPart};

    fn large_system_guide() -> String {
        let mut s = String::from("You are Aumn-Agent, an autonomous systems programming assistant.\n");
        for idx in 1..=90 {
            s.push_str(&format!(
                "Rule {idx}: Maintain prefix cache stability, verify all invariants, and write idiomatic safe Rust.\n"
            ));
        }
        s
    }

    fn sample_tools() -> Vec<ToolSchemaSpec> {
        vec![
            ToolSchemaSpec {
                name: "view_file".to_owned(),
                description: "Read lines from an absolute file path in the workspace".to_owned(),
                parameters_schema: json!({
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": {"type": "string"},
                        "start_line": {"type": "integer"},
                        "end_line": {"type": "integer"}
                    }
                }),
                strict: true,
                deferrable: false,
                priority: 950,
                tags: vec!["fs".to_owned()],
            },
            ToolSchemaSpec {
                name: "run_cargo".to_owned(),
                description: "Execute cargo check or cargo test in isolated target pool".to_owned(),
                parameters_schema: json!({
                    "type": "object",
                    "required": ["subcommand"],
                    "properties": {
                        "subcommand": {"type": "string"},
                        "filter": {"type": "string"}
                    }
                }),
                strict: true,
                deferrable: false,
                priority: 920,
                tags: vec!["build".to_owned()],
            },
        ]
    }

    #[test]
    fn compiler_places_anthropic_breakpoints_and_tracks_multi_turn_prefix_reuse() {
        let mut cfg = CompilerConfig::default();
        cfg.provider = ProviderFamily::Anthropic;
        cfg.model_id = "claude-sonnet-4-20250514".to_owned();
        cfg.breakpoints.expected_remaining_turns = 10;
        cfg.breakpoints.expected_turn_interval_secs = 400; // > 270s -> promotes static tiers to 1h TTL!

        let mut compiler = ContextWindowCompiler::new(cfg).expect("init compiler");
        let sys_t1 = format!("{}\nCurrent time: 2026-12-25T11:10:00Z", large_system_guide());
        let pinned = vec![PinnedResource {
            resource_id: "agents_md".to_owned(),
            uri: "file:///workspace/AGENTS.md".to_owned(),
            title: "Workspace Guidelines".to_owned(),
            content: "Always enforce deterministic ordering across modules.\n".repeat(45),
            slot_kind: ContextSlotKind::PinnedProjectContext,
            stability: StabilityTier::SessionPinned,
            priority: 900,
            relevance_score: 0.95,
            mandatory: true,
            compact_preview: None,
        }];

        let out1 = compiler
            .compile_turn(CompilationInput {
                system_instructions: sys_t1,
                tools: sample_tools(),
                pinned_resources: pinned.clone(),
                session_summary: None,
                history: vec![ContextMessage::user(1, "Inspect src/lib.rs")],
                active_user_turn: Some(ContextMessage::user(2, "Now implement context_engine")),
            })
            .expect("compile turn 1");

        assert!(out1.prefix_diff.is_none());
        assert!(!out1.breakpoint_plan.placements.is_empty());
        assert!(out1.breakpoint_plan.placements.len() <= 4);
        assert_eq!(out1.breakpoint_plan.placements[0].directive.ttl, CacheTtl::Extended1h);
        assert!(out1.breakpoint_plan.economics.expected_multi_turn_savings_units > 500.0);

        let CompiledProviderPayload::Anthropic(ref wire1) = out1.wire_payload else {
            panic!("expected Anthropic wire payload");
        };
        assert!(wire1.explicit_breakpoint_count >= 1 && wire1.explicit_breakpoint_count <= 4);

        // Turn 2: wall-clock timestamp in system prompt advances, tool registration order is reversed,
        // and new assistant + user turns append at tail. Static prefix must stay 100% intact!
        let sys_t2 = format!("{}\nCurrent time: 2026-12-25T11:18:45Z", large_system_guide());
        let mut reversed_tools = sample_tools();
        reversed_tools.reverse();

        let out2 = compiler
            .compile_turn(CompilationInput {
                system_instructions: sys_t2,
                tools: reversed_tools,
                pinned_resources: pinned,
                session_summary: None,
                history: vec![
                    ContextMessage::user(1, "Inspect src/lib.rs"),
                    ContextMessage::user(2, "Now implement context_engine"),
                    ContextMessage::assistant(2, "Implemented core modules."),
                ],
                active_user_turn: Some(ContextMessage::user(3, "Run unit tests")),
            })
            .expect("compile turn 2");

        let diff = out2.prefix_diff.expect("turn 2 diff");
        // Everything prior to the previous ephemeral active_turn matches byte-for-byte!
        assert!(diff.shared_prefix_tokens >= 1400);
        assert!(!matches!(
            diff.cause,
            PrefixDivergenceCause::SystemInstructionMutated { .. }
                | PrefixDivergenceCause::ToolSetMutated { .. }
                | PrefixDivergenceCause::PinnedContextMutated { .. }
        ));

        compiler.record_turn_usage_feedback(TurnUsageFeedback {
            provider_prompt_tokens: out2.budget_diagnostics.compiled_input_tokens,
            provider_cache_read_tokens: diff.shared_prefix_tokens,
            provider_cache_write_tokens: 0,
            provider_output_tokens: 320,
        });
        assert_eq!(compiler.metrics().compiled_turns, 2);
        assert!(compiler.metrics().cumulative_provider_cache_read_tokens >= 1400);
    }

    #[test]
    fn compiler_formats_openai_cache_key_gemini_split_and_deepseek_thinking_strip() {
        // 1. OpenAI: emits deterministic prompt_cache_key and 128-token stride alignment
        let mut oai_cfg = CompilerConfig::default();
        oai_cfg.provider = ProviderFamily::OpenAi;
        oai_cfg.model_id = "gpt-4.1".to_owned();
        let mut oai_compiler = ContextWindowCompiler::new(oai_cfg).expect("oai compiler");
        let oai_out = oai_compiler
            .compile_turn(CompilationInput {
                system_instructions: large_system_guide(),
                tools: sample_tools(),
                pinned_resources: Vec::new(),
                session_summary: None,
                history: Vec::new(),
                active_user_turn: Some(ContextMessage::user(1, "Hello GPT")),
            })
            .expect("oai compile");
        let CompiledProviderPayload::OpenAi(ref oai_wire) = oai_out.wire_payload else {
            panic!("expected OpenAi payload");
        };
        assert!(
            oai_wire
                .prompt_cache_key
                .as_deref()
                .is_some_and(|k| k.starts_with("aumn_ctx_"))
        );
        assert_eq!(oai_out.breakpoint_plan.economics.block_aligned_cached_tokens % 128, 0);

        // 2. Gemini Flash: creates CachedContent split descriptor when static prefix >= 1024 tokens
        let mut gem_cfg = CompilerConfig::default();
        gem_cfg.provider = ProviderFamily::Gemini;
        gem_cfg.model_id = "gemini-2.5-flash".to_owned();
        let mut gem_compiler = ContextWindowCompiler::new(gem_cfg).expect("gemini compiler");
        let gem_out = gem_compiler
            .compile_turn(CompilationInput {
                system_instructions: large_system_guide(),
                tools: sample_tools(),
                pinned_resources: Vec::new(),
                session_summary: None,
                history: Vec::new(),
                active_user_turn: Some(ContextMessage::user(1, "Hello Gemini")),
            })
            .expect("gemini compile");
        let CompiledProviderPayload::Gemini(ref gem_wire) = gem_out.wire_payload else {
            panic!("expected Gemini payload");
        };
        assert!(gem_wire.cached_content_request.is_some());

        // 3. DeepSeek Reasoner: strips historical Thinking traces so KV-cache prefix stays clean
        let mut ds_cfg = CompilerConfig::default();
        ds_cfg.provider = ProviderFamily::DeepSeek;
        ds_cfg.model_id = "deepseek-reasoner".to_owned();
        let mut ds_compiler = ContextWindowCompiler::new(ds_cfg).expect("deepseek compiler");
        let mut past_assistant = ContextMessage::assistant(1, "Final answer from turn 1.");
        past_assistant.parts.insert(
            0,
            ContentPart::Thinking {
                thinking: "Long chain-of-thought reasoning trace...".to_owned(),
                signature: None,
            },
        );
        let ds_out = ds_compiler
            .compile_turn(CompilationInput {
                system_instructions: large_system_guide(),
                tools: sample_tools(),
                pinned_resources: Vec::new(),
                session_summary: None,
                history: vec![ContextMessage::user(1, "Solve step 1"), past_assistant],
                active_user_turn: Some(ContextMessage::user(2, "Solve step 2")),
            })
            .expect("deepseek compile");
        let CompiledProviderPayload::DeepSeek(ref ds_wire) = ds_out.wire_payload else {
            panic!("expected DeepSeek payload");
        };
        assert_eq!(ds_wire.stripped_historical_thinking_blocks, 1);
    }
}
