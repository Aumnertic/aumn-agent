//! Multi-Provider KV-Cache Breakpoint Planner & Expected-Savings Optimizer.
//!
//! Optimizes explicit `cache_control` breakpoint placement for Anthropic/OpenRouter,
//! 1024+128-token prefix alignment & `prompt_cache_key` routing for OpenAI,
//! `CachedContent` static/live split points for Gemini, and 64-token disk-KV block
//! alignment for DeepSeek.

use serde::{Deserialize, Serialize};

use super::DigestHex;
pub use super::cache_economics::ExpectedCacheEconomics;
use super::cache_economics::{
    evaluate_explicit_economics, evaluate_implicit_economics, expected_span_savings,
    zero_cache_economics,
};
use super::types::{
    CacheControlDirective, CacheTtl, CompiledSegment, ContextSlotKind, ProviderFamily,
    StabilityTier,
};

/// Tuning parameters for KV-cache breakpoint optimization.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CacheBreakpointConfig {
    /// Expected number of subsequent turns in the current session used to evaluate write vs read ROI.
    pub expected_remaining_turns: usize,
    /// Expected median pause in seconds between consecutive user/agent turns.
    pub expected_turn_interval_secs: u64,
    /// Minimum net token-delta between two adjacent Anthropic breakpoints to avoid wasting slots.
    pub min_inter_breakpoint_gap_tokens: usize,
    /// Rolling token stride for conversation history breakpoints so anchors advance in quantized steps
    /// rather than paying cache-write surcharges on every single turn.
    pub rolling_history_stride_tokens: usize,
    /// Allow promoting static prefix blocks to 1-hour extended TTL when turn intervals exceed 5m.
    pub allow_extended_1h_ttl: bool,
    /// Gemini `CachedContent` storage cost factor per hour relative to 1x input token price.
    pub gemini_hourly_storage_multiplier: f64,
}

impl Default for CacheBreakpointConfig {
    fn default() -> Self {
        Self {
            expected_remaining_turns: 8,
            expected_turn_interval_secs: 45,
            min_inter_breakpoint_gap_tokens: 1024,
            rolling_history_stride_tokens: 2048,
            allow_extended_1h_ttl: true,
            gemini_hourly_storage_multiplier: 0.35,
        }
    }
}

/// Single chosen breakpoint placement within a compiled segment sequence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BreakpointPlacement {
    pub segment_index: usize,
    pub segment_id: String,
    pub slot_kind: ContextSlotKind,
    pub stability: StabilityTier,
    pub directive: CacheControlDirective,
    pub covered_span_tokens: usize,
    pub expected_net_token_savings: f64,
}

/// Split descriptor for Google Gemini `CachedContent` vs live turn request tail.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GeminiCacheSplitPlan {
    pub should_create_cached_content: bool,
    pub cached_prefix_segment_count: usize,
    pub cached_prefix_tokens: usize,
    pub live_tail_tokens: usize,
    pub recommended_ttl_secs: u64,
    pub cache_resource_fingerprint: DigestHex,
}

/// Complete provider-tailored KV-cache plan emitted by [`CacheBreakpointPlanner`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BreakpointPlan {
    pub provider: ProviderFamily,
    pub model_id: String,
    pub min_cacheable_tokens: usize,
    pub block_stride_tokens: usize,
    pub placements: Vec<BreakpointPlacement>,
    pub openai_prompt_cache_key: Option<String>,
    pub gemini_split: Option<GeminiCacheSplitPlan>,
    pub economics: ExpectedCacheEconomics,
}

/// Expected-savings optimizer for multi-provider KV-cache prefix management.
#[derive(Debug, Clone, Default)]
pub struct CacheBreakpointPlanner {
    config: CacheBreakpointConfig,
}

impl CacheBreakpointPlanner {
    /// Creates a new planner with the given configuration.
    pub const fn new(config: CacheBreakpointConfig) -> Self {
        Self { config }
    }

    /// Returns a reference to the active planner configuration.
    pub const fn config(&self) -> &CacheBreakpointConfig {
        &self.config
    }

    /// Computes the optimal breakpoint plan for `segments` and mutates `segments` to attach
    /// [`CacheControlDirective`] markers on chosen breakpoint blocks.
    pub fn plan_and_annotate(
        &self,
        provider: ProviderFamily,
        model_id: &str,
        segments: &mut [CompiledSegment],
    ) -> BreakpointPlan {
        for seg in segments.iter_mut() {
            seg.cache_directive = None;
        }

        let plan = self.compute_plan(provider, model_id, segments);
        for placement in &plan.placements {
            if let Some(seg) = segments.get_mut(placement.segment_index) {
                seg.cache_directive = Some(placement.directive.clone());
            }
        }
        plan
    }

    /// Pure computation of a [`BreakpointPlan`] without mutating `segments`.
    pub fn compute_plan(
        &self,
        provider: ProviderFamily,
        model_id: &str,
        segments: &[CompiledSegment],
    ) -> BreakpointPlan {
        let min_tokens = provider.min_cacheable_tokens(model_id);
        let stride = provider.prefix_block_stride();
        let total_tokens: usize = segments.iter().map(|s| s.token_count).sum();

        match provider {
            ProviderFamily::Anthropic | ProviderFamily::OpenRouter => {
                self.plan_anthropic_style(provider, model_id, min_tokens, stride, total_tokens, segments)
            }
            ProviderFamily::OpenAi => {
                self.plan_openai_style(provider, model_id, min_tokens, stride, total_tokens, segments)
            }
            ProviderFamily::Gemini => {
                self.plan_gemini_style(provider, model_id, min_tokens, stride, total_tokens, segments)
            }
            ProviderFamily::DeepSeek | ProviderFamily::LocalLlama => {
                self.plan_implicit_block_style(provider, model_id, min_tokens, stride, total_tokens, segments)
            }
        }
    }

    fn plan_anthropic_style(
        &self,
        provider: ProviderFamily,
        model_id: &str,
        min_tokens: usize,
        stride: usize,
        total_tokens: usize,
        segments: &[CompiledSegment],
    ) -> BreakpointPlan {
        let max_slots = provider.max_explicit_breakpoints();
        if segments.is_empty() || total_tokens < min_tokens || max_slots == 0 {
            return BreakpointPlan {
                provider,
                model_id: model_id.to_owned(),
                min_cacheable_tokens: min_tokens,
                block_stride_tokens: stride,
                placements: Vec::new(),
                openai_prompt_cache_key: None,
                gemini_split: None,
                economics: zero_cache_economics(total_tokens),
            };
        }

        // Precompute cumulative token sums at each segment boundary.
        let mut cumulative = Vec::with_capacity(segments.len());
        let mut running = 0_usize;
        for seg in segments {
            running += seg.token_count;
            cumulative.push(running);
        }

        // Collect natural tier/category transition candidates + stride-aligned history checkpoints.
        let candidates = self.select_anthropic_candidates(segments, &cumulative, min_tokens);

        // Dynamic programming over candidate indices to choose up to `max_slots` breakpoints
        // maximizing expected multi-turn token cost savings.
        let placements =
            self.solve_optimal_breakpoints(provider, segments, &cumulative, &candidates, max_slots);

        let cached_tokens = placements
            .last()
            .map_or(0, |p| p.directive.cumulative_prefix_tokens);
        let economics = self.evaluate_explicit_economics(provider, total_tokens, &placements);

        BreakpointPlan {
            provider,
            model_id: model_id.to_owned(),
            min_cacheable_tokens: min_tokens,
            block_stride_tokens: stride,
            placements,
            openai_prompt_cache_key: None,
            gemini_split: None,
            economics: ExpectedCacheEconomics {
                cache_eligible_prefix_tokens: cached_tokens,
                block_aligned_cached_tokens: cached_tokens,
                ..economics
            },
        }
    }

    fn select_anthropic_candidates(
        &self,
        segments: &[CompiledSegment],
        cumulative: &[usize],
        min_tokens: usize,
    ) -> Vec<usize> {
        let mut indices = Vec::new();
        let mut next_history_stride = self.config.rolling_history_stride_tokens.max(min_tokens);

        for (idx, seg) in segments.iter().enumerate() {
            let cum = cumulative[idx];
            if cum < min_tokens {
                continue;
            }
            // Never place a cache breakpoint on single-turn ephemeral user input at the tail.
            if seg.stability == StabilityTier::Ephemeral
                || seg.slot_kind == ContextSlotKind::ActiveTurnInput
            {
                continue;
            }

            let is_last_of_slot = segments
                .get(idx + 1)
                .is_none_or(|next| next.slot_kind != seg.slot_kind);
            let is_last_of_stability = segments
                .get(idx + 1)
                .is_none_or(|next| next.stability != seg.stability);

            if matches!(
                seg.slot_kind,
                ContextSlotKind::StaticInstructions
                    | ContextSlotKind::ToolSchemas
                    | ContextSlotKind::PinnedProjectContext
                    | ContextSlotKind::SessionSummary
            ) && (is_last_of_slot || is_last_of_stability)
            {
                indices.push(idx);
                if cum >= next_history_stride {
                    next_history_stride =
                        ((cum / self.config.rolling_history_stride_tokens.max(512)) + 1)
                            * self.config.rolling_history_stride_tokens.max(512);
                }
                continue;
            }

            // For conversation history / retrieved memory, anchor only on quantized stride steps
            // so the breakpoint stays fixed across intermediate turns until the next stride!
            if seg.slot_kind == ContextSlotKind::ConversationHistory && cum >= next_history_stride {
                indices.push(idx);
                let step = self.config.rolling_history_stride_tokens.max(512);
                next_history_stride = ((cum / step) + 1) * step;
            }
        }

        indices.sort_unstable();
        indices.dedup();
        indices
    }

    fn solve_optimal_breakpoints(
        &self,
        provider: ProviderFamily,
        segments: &[CompiledSegment],
        cumulative: &[usize],
        candidates: &[usize],
        max_slots: usize,
    ) -> Vec<BreakpointPlacement> {
        if candidates.is_empty() {
            return Vec::new();
        }

        let m = candidates.len();
        let k_max = max_slots.min(m);
        // dp[k][i] = (best_total_savings, prev_candidate_opt) ending at candidate `i` using `k` slots (1-indexed k).
        let mut dp = vec![vec![(f64::NEG_INFINITY, None::<usize>); m]; k_max + 1];

        for (i, &seg_idx) in candidates.iter().enumerate() {
            let span_tokens = cumulative[seg_idx];
            let ttl = self.choose_ttl_for_tier(segments[seg_idx].stability);
            let savings = self.expected_span_savings(
                provider,
                span_tokens,
                segments[seg_idx].stability,
                ttl,
            );
            if savings > 0.0 {
                dp[1][i] = (savings, None);
            }
        }

        for slots in 2..=k_max {
            for i in 0..m {
                let seg_idx = candidates[i];
                let cum_i = cumulative[seg_idx];
                let ttl_i = self.choose_ttl_for_tier(segments[seg_idx].stability);

                for j in 0..i {
                    let prev_score = dp[slots - 1][j].0;
                    if !prev_score.is_finite() {
                        continue;
                    }
                    let prev_cum = cumulative[candidates[j]];
                    let delta_tokens = cum_i.saturating_sub(prev_cum);
                    if delta_tokens < self.config.min_inter_breakpoint_gap_tokens {
                        continue;
                    }
                    let marginal = self.expected_span_savings(
                        provider,
                        delta_tokens,
                        segments[seg_idx].stability,
                        ttl_i,
                    );
                    if marginal <= 0.0 {
                        continue;
                    }
                    let candidate_total = prev_score + marginal;
                    if candidate_total > dp[slots][i].0 {
                        dp[slots][i] = (candidate_total, Some(j));
                    }
                }
            }
        }

        // Locate global optimum across `1..=k_max` slots and ending candidate `0..m`.
        let mut best_score = 0.0_f64;
        let mut best_state: Option<(usize, usize)> = None;
        for (slots, slot_row) in dp.iter().enumerate().take(k_max + 1).skip(1) {
            for (i, &(score, _)) in slot_row.iter().enumerate() {
                if score > best_score {
                    best_score = score;
                    best_state = Some((slots, i));
                }
            }
        }

        let Some((mut cur_slots, mut cur_i)) = best_state else {
            return Vec::new();
        };

        let mut chosen_candidates = Vec::with_capacity(cur_slots);
        loop {
            chosen_candidates.push(cur_i);
            if let Some(prev_j) = dp[cur_slots][cur_i].1 {
                cur_slots -= 1;
                cur_i = prev_j;
            } else {
                break;
            }
        }
        chosen_candidates.reverse();

        let mut placements = Vec::with_capacity(chosen_candidates.len());
        let mut prev_cum = 0_usize;
        for (rank, cand_pos) in chosen_candidates.into_iter().enumerate() {
            let seg_idx = candidates[cand_pos];
            let seg = &segments[seg_idx];
            let cum_tokens = cumulative[seg_idx];
            let span_tokens = cum_tokens.saturating_sub(prev_cum);
            let ttl = self.choose_ttl_for_tier(seg.stability);
            let savings = self.expected_span_savings(provider, span_tokens, seg.stability, ttl);

            placements.push(BreakpointPlacement {
                segment_index: seg_idx,
                segment_id: seg.segment_id.clone(),
                slot_kind: seg.slot_kind,
                stability: seg.stability,
                directive: CacheControlDirective {
                    provider,
                    ttl,
                    scope_label: format!("bp{}_{}", rank + 1, seg.slot_kind.as_str()),
                    cumulative_prefix_tokens: cum_tokens,
                },
                covered_span_tokens: span_tokens,
                expected_net_token_savings: savings,
            });
            prev_cum = cum_tokens;
        }
        placements
    }

    fn plan_openai_style(
        &self,
        provider: ProviderFamily,
        model_id: &str,
        min_tokens: usize,
        stride: usize,
        total_tokens: usize,
        segments: &[CompiledSegment],
    ) -> BreakpointPlan {
        // OpenAI caches stable prefixes >= 1024 tokens in 128-token increments automatically,
        // routed consistently via `prompt_cache_key`.
        let mut stable_prefix_tokens = 0_usize;
        let mut key_seed = String::new();
        for seg in segments {
            if seg.stability == StabilityTier::Ephemeral {
                break;
            }
            stable_prefix_tokens += seg.token_count;
            if matches!(
                seg.stability,
                StabilityTier::Immutable | StabilityTier::SessionPinned
            ) {
                key_seed.push_str(seg.fingerprint.short());
                key_seed.push(':');
            }
        }

        let cache_key = if key_seed.is_empty() {
            None
        } else {
            let digest = CompiledSegment::compute_fingerprint(
                ContextSlotKind::StaticInstructions,
                model_id,
                &key_seed,
            );
            Some(format!("aumn_ctx_{}", &digest.as_str()[..20]))
        };

        let aligned_tokens = if stable_prefix_tokens < min_tokens {
            0
        } else {
            min_tokens + ((stable_prefix_tokens - min_tokens) / stride) * stride
        };

        let economics = self.evaluate_implicit_economics(
            provider,
            total_tokens,
            stable_prefix_tokens,
            aligned_tokens,
        );

        BreakpointPlan {
            provider,
            model_id: model_id.to_owned(),
            min_cacheable_tokens: min_tokens,
            block_stride_tokens: stride,
            placements: Vec::new(),
            openai_prompt_cache_key: cache_key,
            gemini_split: None,
            economics,
        }
    }

    fn plan_gemini_style(
        &self,
        provider: ProviderFamily,
        model_id: &str,
        min_tokens: usize,
        stride: usize,
        total_tokens: usize,
        segments: &[CompiledSegment],
    ) -> BreakpointPlan {
        let mut split_count = 0_usize;
        let mut prefix_tokens = 0_usize;
        let mut hash_buf = String::new();

        for seg in segments {
            if matches!(
                seg.stability,
                StabilityTier::Immutable | StabilityTier::SessionPinned | StabilityTier::SemiStable
            ) {
                split_count += 1;
                prefix_tokens += seg.token_count;
                hash_buf.push_str(seg.fingerprint.as_str());
                hash_buf.push('|');
            } else {
                break;
            }
        }

        let session_duration_secs = (self.config.expected_remaining_turns as u64)
            .saturating_mul(self.config.expected_turn_interval_secs.max(15))
            .clamp(300, 7200);
        let ttl_hours = (session_duration_secs as f64) / 3600.0;
        let storage_surcharge =
            (prefix_tokens as f64) * self.config.gemini_hourly_storage_multiplier * ttl_hours;
        let per_turn_discount = (prefix_tokens as f64) * (1.0 - provider.cache_read_multiplier());
        let expected_reads = (self.config.expected_remaining_turns as f64) * 0.90;
        let net_savings = expected_reads * per_turn_discount - storage_surcharge;

        let should_cache = prefix_tokens >= min_tokens && split_count > 0 && net_savings > 0.0;
        let fingerprint = CompiledSegment::compute_fingerprint(
            ContextSlotKind::StaticInstructions,
            model_id,
            &hash_buf,
        );

        let mut placements = Vec::new();
        if should_cache {
            let last_idx = split_count - 1;
            let seg = &segments[last_idx];
            placements.push(BreakpointPlacement {
                segment_index: last_idx,
                segment_id: seg.segment_id.clone(),
                slot_kind: seg.slot_kind,
                stability: seg.stability,
                directive: CacheControlDirective {
                    provider,
                    ttl: CacheTtl::CustomSeconds(session_duration_secs),
                    scope_label: "gemini_cached_content_boundary".to_owned(),
                    cumulative_prefix_tokens: prefix_tokens,
                },
                covered_span_tokens: prefix_tokens,
                expected_net_token_savings: net_savings,
            });
        }

        let active_cached = if should_cache { prefix_tokens } else { 0 };
        let aligned = (active_cached / stride.max(1)) * stride.max(1);
        let uncached = total_tokens.saturating_sub(active_cached);
        let cold_cost = (total_tokens as f64) + if should_cache { storage_surcharge } else { 0.0 };
        let warm_cost =
            (active_cached as f64) * provider.cache_read_multiplier() + (uncached as f64);

        let split = GeminiCacheSplitPlan {
            should_create_cached_content: should_cache,
            cached_prefix_segment_count: if should_cache { split_count } else { 0 },
            cached_prefix_tokens: active_cached,
            live_tail_tokens: uncached,
            recommended_ttl_secs: session_duration_secs,
            cache_resource_fingerprint: fingerprint,
        };

        BreakpointPlan {
            provider,
            model_id: model_id.to_owned(),
            min_cacheable_tokens: min_tokens,
            block_stride_tokens: stride,
            placements,
            openai_prompt_cache_key: None,
            gemini_split: Some(split),
            economics: ExpectedCacheEconomics {
                total_prompt_tokens: total_tokens,
                cache_eligible_prefix_tokens: active_cached,
                block_aligned_cached_tokens: aligned,
                uncached_tail_tokens: uncached,
                uncached_baseline_cost_units: total_tokens as f64,
                cold_first_turn_cost_units: cold_cost,
                warm_subsequent_turn_cost_units: warm_cost,
                expected_multi_turn_savings_units: net_savings.max(0.0),
                break_even_turns: if should_cache { 2 } else { 0 },
            },
        }
    }

    fn plan_implicit_block_style(
        &self,
        provider: ProviderFamily,
        model_id: &str,
        min_tokens: usize,
        stride: usize,
        total_tokens: usize,
        segments: &[CompiledSegment],
    ) -> BreakpointPlan {
        let mut eligible = 0_usize;
        for seg in segments {
            if seg.stability == StabilityTier::Ephemeral {
                break;
            }
            eligible += seg.token_count;
        }
        let aligned = if eligible < min_tokens {
            0
        } else {
            (eligible / stride.max(1)) * stride.max(1)
        };
        let economics =
            self.evaluate_implicit_economics(provider, total_tokens, eligible, aligned);

        BreakpointPlan {
            provider,
            model_id: model_id.to_owned(),
            min_cacheable_tokens: min_tokens,
            block_stride_tokens: stride,
            placements: Vec::new(),
            openai_prompt_cache_key: None,
            gemini_split: None,
            economics,
        }
    }

    fn choose_ttl_for_tier(&self, tier: StabilityTier) -> CacheTtl {
        if self.config.allow_extended_1h_ttl
            && self.config.expected_turn_interval_secs > 270
            && self.config.expected_remaining_turns >= 3
            && matches!(tier, StabilityTier::Immutable | StabilityTier::SessionPinned)
        {
            CacheTtl::Extended1h
        } else {
            CacheTtl::Ephemeral5m
        }
    }

    fn expected_span_savings(
        &self,
        provider: ProviderFamily,
        span_tokens: usize,
        tier: StabilityTier,
        ttl: CacheTtl,
    ) -> f64 {
        expected_span_savings(
            provider,
            span_tokens,
            tier,
            ttl,
            self.config.expected_remaining_turns,
        )
    }

    fn evaluate_explicit_economics(
        &self,
        provider: ProviderFamily,
        total_tokens: usize,
        placements: &[BreakpointPlacement],
    ) -> ExpectedCacheEconomics {
        evaluate_explicit_economics(provider, total_tokens, placements)
    }

    fn evaluate_implicit_economics(
        &self,
        provider: ProviderFamily,
        total_tokens: usize,
        eligible_tokens: usize,
        aligned_tokens: usize,
    ) -> ExpectedCacheEconomics {
        evaluate_implicit_economics(
            provider,
            total_tokens,
            eligible_tokens,
            aligned_tokens,
            self.config.expected_remaining_turns,
        )
    }
}
