//! Expected Multi-Turn KV-Cache Economics & Break-Even ROI Calculator.
//!
//! Evaluates cold cache-write surcharges vs warm cache-read discounts over geometric
//! stability survival curves across Anthropic, OpenAI, Gemini, DeepSeek, and local engines.

use serde::{Deserialize, Serialize};

use super::cache_breakpoints::BreakpointPlacement;
use super::types::{CacheTtl, ProviderFamily, StabilityTier};

/// Economic evaluation of a cache plan expressed in normalized input-token cost units
/// (where `1.0` equals 1 uncached input token).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpectedCacheEconomics {
    pub total_prompt_tokens: usize,
    pub cache_eligible_prefix_tokens: usize,
    pub block_aligned_cached_tokens: usize,
    pub uncached_tail_tokens: usize,
    pub uncached_baseline_cost_units: f64,
    pub cold_first_turn_cost_units: f64,
    pub warm_subsequent_turn_cost_units: f64,
    pub expected_multi_turn_savings_units: f64,
    pub break_even_turns: usize,
}

/// Returns baseline zero-savings economics when caching is inactive or below minimum threshold.
pub const fn zero_cache_economics(total_tokens: usize) -> ExpectedCacheEconomics {
    ExpectedCacheEconomics {
        total_prompt_tokens: total_tokens,
        cache_eligible_prefix_tokens: 0,
        block_aligned_cached_tokens: 0,
        uncached_tail_tokens: total_tokens,
        uncached_baseline_cost_units: total_tokens as f64,
        cold_first_turn_cost_units: total_tokens as f64,
        warm_subsequent_turn_cost_units: total_tokens as f64,
        expected_multi_turn_savings_units: 0.0,
        break_even_turns: 0,
    }
}

/// Computes expected net token-cost savings of placing a cache breakpoint covering `span_tokens`
/// with stability `tier` and `ttl` across `expected_remaining_turns`.
pub fn expected_span_savings(
    provider: ProviderFamily,
    span_tokens: usize,
    tier: StabilityTier,
    ttl: CacheTtl,
    expected_remaining_turns: usize,
) -> f64 {
    if span_tokens == 0 || expected_remaining_turns == 0 {
        return 0.0;
    }
    let write_surcharge = (provider.cache_write_multiplier(ttl) - 1.0).max(0.0);
    let read_saving = (1.0 - provider.cache_read_multiplier()).max(0.0);
    let p = tier.survival_probability();

    let mut expected_warm_hits = 0.0_f64;
    let mut p_pow = 1.0_f64;
    for _ in 0..expected_remaining_turns {
        p_pow *= p;
        expected_warm_hits += p_pow;
    }
    (span_tokens as f64) * (expected_warm_hits * read_saving - write_surcharge)
}

/// Evaluates full cold/warm cost units and break-even turn horizon for explicit breakpoints.
pub fn evaluate_explicit_economics(
    provider: ProviderFamily,
    total_tokens: usize,
    placements: &[BreakpointPlacement],
) -> ExpectedCacheEconomics {
    if placements.is_empty() {
        return zero_cache_economics(total_tokens);
    }

    let mut cold_cost = 0.0_f64;
    let mut warm_cost = 0.0_f64;
    let mut total_savings = 0.0_f64;
    let mut covered = 0_usize;

    for p in placements {
        let span = p.covered_span_tokens as f64;
        cold_cost += span * provider.cache_write_multiplier(p.directive.ttl);
        warm_cost += span * provider.cache_read_multiplier();
        total_savings += p.expected_net_token_savings;
        covered += p.covered_span_tokens;
    }

    let uncached = total_tokens.saturating_sub(covered);
    cold_cost += uncached as f64;
    warm_cost += uncached as f64;

    let baseline = total_tokens as f64;
    let write_penalty = (cold_cost - baseline).max(0.0);
    let per_warm_turn_gain = (baseline - warm_cost).max(1e-6);
    let break_even = 1 + (write_penalty / per_warm_turn_gain).ceil() as usize;

    ExpectedCacheEconomics {
        total_prompt_tokens: total_tokens,
        cache_eligible_prefix_tokens: covered,
        block_aligned_cached_tokens: covered,
        uncached_tail_tokens: uncached,
        uncached_baseline_cost_units: baseline,
        cold_first_turn_cost_units: cold_cost,
        warm_subsequent_turn_cost_units: warm_cost,
        expected_multi_turn_savings_units: total_savings.max(0.0),
        break_even_turns: break_even,
    }
}

/// Evaluates implicit block-aligned prefix caching economics (OpenAI, DeepSeek, LocalLlama).
pub fn evaluate_implicit_economics(
    provider: ProviderFamily,
    total_tokens: usize,
    eligible_tokens: usize,
    aligned_tokens: usize,
    expected_remaining_turns: usize,
) -> ExpectedCacheEconomics {
    if aligned_tokens == 0 {
        return ExpectedCacheEconomics {
            cache_eligible_prefix_tokens: eligible_tokens,
            ..zero_cache_economics(total_tokens)
        };
    }
    let uncached = total_tokens.saturating_sub(aligned_tokens);
    let baseline = total_tokens as f64;
    let warm_cost =
        (aligned_tokens as f64) * provider.cache_read_multiplier() + (uncached as f64);
    let per_turn_gain = (baseline - warm_cost).max(0.0);
    let expected_savings = per_turn_gain * (expected_remaining_turns as f64) * 0.85;

    ExpectedCacheEconomics {
        total_prompt_tokens: total_tokens,
        cache_eligible_prefix_tokens: eligible_tokens,
        block_aligned_cached_tokens: aligned_tokens,
        uncached_tail_tokens: uncached,
        uncached_baseline_cost_units: baseline,
        cold_first_turn_cost_units: baseline,
        warm_subsequent_turn_cost_units: warm_cost,
        expected_multi_turn_savings_units: expected_savings,
        break_even_turns: 1,
    }
}
