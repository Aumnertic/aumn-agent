//! Router Spend Ledger, Tier Attribution & Counterfactual Policy Replay Simulator.
//!
//! Tracks live per-turn USD spend, KV-cache affinity hit rates, failover recoveries, and hedge
//! tail-latency wins, and supports offline counterfactual policy evaluation ("what would our
//! cost, average quality prior, and tier mix have been under alternative RouteLLM thresholds?").

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::context_engine::types::ProviderFamily;

use super::catalog::{ModelCatalog, ModelTier};
use super::classifier::ClassifierWeights;

/// Recorded telemetry trace for a single routed turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutedTurnRecord {
    pub turn_seq: u64,
    pub chosen_endpoint_id: String,
    pub provider: ProviderFamily,
    pub tier: ModelTier,
    pub strong_win_probability: f64,
    pub prompt_tokens: usize,
    pub warm_cached_tokens: usize,
    pub output_tokens: usize,
    pub thinking_tokens: usize,
    pub realized_cost_usd: f64,
    pub realized_latency_ms: f64,
    pub failover_hops_used: usize,
    pub hedge_spawned: bool,
}

/// Aggregated router cost and reliability summary across a session or deployment window.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RouterSummarySnapshot {
    pub total_turns: u64,
    pub total_cost_usd: f64,
    pub uncached_counterfactual_cost_usd: f64,
    pub cache_affinity_savings_usd: f64,
    pub average_latency_ms: f64,
    pub failover_turn_count: u64,
    pub hedged_turn_count: u64,
    pub turns_by_tier: BTreeMap<ModelTier, u64>,
    pub spend_usd_by_provider: BTreeMap<ProviderFamily, f64>,
}

/// Result of replaying recorded turn traces against candidate [`ClassifierWeights`] thresholds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CounterfactualReplayReport {
    pub evaluated_turns: usize,
    pub historical_cost_usd: f64,
    pub simulated_cost_usd: f64,
    pub cost_delta_usd: f64,
    pub historical_mean_quality_prior: f64,
    pub simulated_mean_quality_prior: f64,
    pub simulated_tier_counts: BTreeMap<ModelTier, usize>,
}

/// Append-only bounded spend ledger and counterfactual policy simulator.
#[derive(Debug, Clone)]
pub struct RouterTelemetryLedger {
    max_retained_records: usize,
    next_seq: u64,
    records: Vec<RoutedTurnRecord>,
    cumulative_turns: u64,
    cumulative_cost_usd: f64,
    cumulative_uncached_cost_usd: f64,
    cumulative_latency_ms: f64,
    cumulative_failovers: u64,
    cumulative_hedges: u64,
    turns_by_tier: BTreeMap<ModelTier, u64>,
    spend_by_provider: BTreeMap<ProviderFamily, f64>,
}

impl Default for RouterTelemetryLedger {
    fn default() -> Self {
        Self::new(2_048)
    }
}

impl RouterTelemetryLedger {
    /// Creates a new telemetry ledger retaining up to `max_retained_records` recent traces for replay.
    pub fn new(max_retained_records: usize) -> Self {
        Self {
            max_retained_records: max_retained_records.max(32),
            next_seq: 1,
            records: Vec::new(),
            cumulative_turns: 0,
            cumulative_cost_usd: 0.0,
            cumulative_uncached_cost_usd: 0.0,
            cumulative_latency_ms: 0.0,
            cumulative_failovers: 0,
            cumulative_hedges: 0,
            turns_by_tier: BTreeMap::new(),
            spend_by_provider: BTreeMap::new(),
        }
    }

    /// Appends a completed turn routing record and updates cumulative spend counters.
    #[allow(clippy::too_many_arguments)]
    pub fn record_turn(
        &mut self,
        catalog: &ModelCatalog,
        chosen_endpoint_id: &str,
        strong_win_probability: f64,
        prompt_tokens: usize,
        warm_cached_tokens: usize,
        output_tokens: usize,
        thinking_tokens: usize,
        realized_latency_ms: f64,
        failover_hops_used: usize,
        hedge_spawned: bool,
    ) -> Option<RoutedTurnRecord> {
        let ep = catalog.get(chosen_endpoint_id)?;
        let cold_tokens = prompt_tokens.saturating_sub(warm_cached_tokens);
        let realized_cost = ep.pricing.estimate_turn_cost_usd(
            warm_cached_tokens,
            cold_tokens,
            output_tokens,
            thinking_tokens,
        );
        let uncached_cost = ep.pricing.estimate_turn_cost_usd(
            0,
            prompt_tokens,
            output_tokens,
            thinking_tokens,
        );

        let rec = RoutedTurnRecord {
            turn_seq: self.next_seq,
            chosen_endpoint_id: chosen_endpoint_id.to_owned(),
            provider: ep.provider,
            tier: ep.tier,
            strong_win_probability,
            prompt_tokens,
            warm_cached_tokens,
            output_tokens,
            thinking_tokens,
            realized_cost_usd: realized_cost,
            realized_latency_ms,
            failover_hops_used,
            hedge_spawned,
        };
        self.next_seq += 1;

        self.cumulative_turns += 1;
        self.cumulative_cost_usd += realized_cost;
        self.cumulative_uncached_cost_usd += uncached_cost;
        self.cumulative_latency_ms += realized_latency_ms;
        if failover_hops_used > 0 {
            self.cumulative_failovers += 1;
        }
        if hedge_spawned {
            self.cumulative_hedges += 1;
        }
        *self.turns_by_tier.entry(ep.tier).or_insert(0) += 1;
        *self.spend_by_provider.entry(ep.provider).or_insert(0.0) += realized_cost;

        if self.records.len() >= self.max_retained_records {
            self.records.remove(0);
        }
        self.records.push(rec.clone());
        Some(rec)
    }

    /// Exports an aggregated [`RouterSummarySnapshot`].
    pub fn summary(&self) -> RouterSummarySnapshot {
        let avg_lat = if self.cumulative_turns == 0 {
            0.0
        } else {
            self.cumulative_latency_ms / (self.cumulative_turns as f64)
        };
        RouterSummarySnapshot {
            total_turns: self.cumulative_turns,
            total_cost_usd: self.cumulative_cost_usd,
            uncached_counterfactual_cost_usd: self.cumulative_uncached_cost_usd,
            cache_affinity_savings_usd: (self.cumulative_uncached_cost_usd
                - self.cumulative_cost_usd)
                .max(0.0),
            average_latency_ms: avg_lat,
            failover_turn_count: self.cumulative_failovers,
            hedged_turn_count: self.cumulative_hedges,
            turns_by_tier: self.turns_by_tier.clone(),
            spend_usd_by_provider: self.spend_by_provider.clone(),
        }
    }

    /// Replays retained turn traces against `candidate_weights` (`tau_standard`, `tau_frontier`,
    /// `tau_reasoning`) to estimate counterfactual cost vs quality trade-offs before updating policy.
    pub fn replay_threshold_counterfactual(
        &self,
        catalog: &ModelCatalog,
        candidate_weights: &ClassifierWeights,
    ) -> CounterfactualReplayReport {
        if self.records.is_empty() {
            return CounterfactualReplayReport {
                evaluated_turns: 0,
                historical_cost_usd: 0.0,
                simulated_cost_usd: 0.0,
                cost_delta_usd: 0.0,
                historical_mean_quality_prior: 0.0,
                simulated_mean_quality_prior: 0.0,
                simulated_tier_counts: BTreeMap::new(),
            };
        }

        // Pre-select representative best-value enabled endpoint per tier.
        let mut tier_rep = BTreeMap::new();
        for tier in [
            ModelTier::Fast,
            ModelTier::Standard,
            ModelTier::Frontier,
            ModelTier::Reasoning,
        ] {
            let best = catalog
                .enabled_endpoints()
                .filter(|e| e.tier == tier)
                .max_by(|a, b| {
                    let ratio_a = a.capabilities.quality_prior / a.pricing.output_usd_per_1m.max(0.1);
                    let ratio_b = b.capabilities.quality_prior / b.pricing.output_usd_per_1m.max(0.1);
                    ratio_a.total_cmp(&ratio_b)
                });
            if let Some(ep) = best {
                tier_rep.insert(tier, ep);
            }
        }

        let mut hist_cost = 0.0_f64;
        let mut sim_cost = 0.0_f64;
        let mut hist_qual_sum = 0.0_f64;
        let mut sim_qual_sum = 0.0_f64;
        let mut sim_tiers: BTreeMap<ModelTier, usize> = BTreeMap::new();

        for rec in &self.records {
            hist_cost += rec.realized_cost_usd;
            let hist_q = catalog
                .get(&rec.chosen_endpoint_id)
                .map_or(0.80, |e| e.capabilities.quality_prior);
            hist_qual_sum += hist_q;

            let p = rec.strong_win_probability;
            let sim_tier = if p >= candidate_weights.tau_reasoning {
                ModelTier::Reasoning
            } else if p >= candidate_weights.tau_frontier {
                ModelTier::Frontier
            } else if p >= candidate_weights.tau_standard {
                ModelTier::Standard
            } else {
                ModelTier::Fast
            };
            *sim_tiers.entry(sim_tier).or_insert(0) += 1;

            if let Some(sim_ep) = tier_rep.get(&sim_tier) {
                let cold = rec.prompt_tokens.saturating_sub(rec.warm_cached_tokens);
                sim_cost += sim_ep.pricing.estimate_turn_cost_usd(
                    rec.warm_cached_tokens,
                    cold,
                    rec.output_tokens,
                    rec.thinking_tokens,
                );
                sim_qual_sum += sim_ep.capabilities.quality_prior;
            } else {
                sim_cost += rec.realized_cost_usd;
                sim_qual_sum += hist_q;
            }
        }

        let n = self.records.len() as f64;
        CounterfactualReplayReport {
            evaluated_turns: self.records.len(),
            historical_cost_usd: hist_cost,
            simulated_cost_usd: sim_cost,
            cost_delta_usd: sim_cost - hist_cost,
            historical_mean_quality_prior: hist_qual_sum / n,
            simulated_mean_quality_prior: sim_qual_sum / n,
            simulated_tier_counts: sim_tiers,
        }
    }
}
