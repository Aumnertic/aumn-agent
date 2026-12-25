//! Priority Multiple-Choice Knapsack (MCKP) Context Window Slot Allocator.
//!
//! Solves budget-constrained context selection across variable-resolution candidate groups
//! (`Full`, `CompactPreview`, `PointerStub`, or `Omitted`) while enforcing mandatory pins,
//! atomic `tool_use` + `tool_result` group integrity, recency decay, and KV-cache prefix
//! residency bonuses.

use serde::{Deserialize, Serialize};

use super::types::{ContextSlotKind, StabilityTier};
use super::{ContextEngineError, Result};

/// Resolution fidelity level chosen for a [`CandidateGroup`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VariantResolution {
    /// Complete, unmodified content payload.
    Full,
    /// Summarized or head/tail preview representation.
    CompactPreview,
    /// Minimal 1-line handle or archive pointer stub.
    PointerStub,
}

impl VariantResolution {
    /// Canonical snake_case label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::CompactPreview => "compact_preview",
            Self::PointerStub => "pointer_stub",
        }
    }

    /// Default fraction of the group's full utility retained at this fidelity level.
    pub const fn fidelity_retention_factor(self) -> f64 {
        match self {
            Self::Full => 1.0,
            Self::CompactPreview => 0.68,
            Self::PointerStub => 0.28,
        }
    }
}

/// Concrete representation option within a [`CandidateGroup`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateVariant {
    pub resolution: VariantResolution,
    pub token_cost: usize,
    pub utility_multiplier: f64,
    pub payload_tag: String,
}

impl CandidateVariant {
    /// Creates a variant using the resolution's standard fidelity retention multiplier.
    pub fn standard(
        resolution: VariantResolution,
        token_cost: usize,
        payload_tag: impl Into<String>,
    ) -> Self {
        Self {
            resolution,
            token_cost,
            utility_multiplier: resolution.fidelity_retention_factor(),
            payload_tag: payload_tag.into(),
        }
    }
}

/// Indivisible allocation unit (e.g., a pinned file, tool schema, or atomic tool-call + result span).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateGroup {
    pub group_id: String,
    pub slot_kind: ContextSlotKind,
    pub stability: StabilityTier,
    pub canonical_order: usize,
    pub priority: u16,
    pub relevance_score: f64,
    pub age_turns: usize,
    pub mandatory: bool,
    pub pinned: bool,
    pub warm_in_prefix_cache: bool,
    pub variants: Vec<CandidateVariant>,
}

/// Outcome recorded for each [`CandidateGroup`] evaluated by the solver.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AllocationDecision {
    pub group_id: String,
    pub slot_kind: ContextSlotKind,
    pub canonical_order: usize,
    pub selected_resolution: Option<VariantResolution>,
    pub selected_payload_tag: Option<String>,
    pub allocated_tokens: usize,
    pub full_variant_tokens: usize,
    pub realized_utility: f64,
    pub mandatory: bool,
}

/// Complete allocation solution returned by [`KnapsackAllocator::solve`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnapsackSolution {
    pub token_budget: usize,
    pub total_allocated_tokens: usize,
    pub remaining_slack_tokens: usize,
    pub total_realized_utility: f64,
    pub selected_groups_count: usize,
    pub downgraded_groups_count: usize,
    pub evicted_groups_count: usize,
    pub decisions: Vec<AllocationDecision>,
}

/// Configuration weights governing utility scoring and quantized MCKP dynamic programming.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AllocatorConfig {
    /// Maximum quantized budget buckets in the DP table (bounds runtime to `O(N * max_dp_buckets)`).
    pub max_dp_buckets: usize,
    /// Exponential recency decay constant `lambda` applied per turn of age (`exp(-lambda * age)`).
    pub recency_decay_lambda: f64,
    /// Multiplicative utility boost for items currently warm in the provider's prefix KV cache.
    pub prefix_cache_residency_boost: f64,
    /// Multiplicative utility boost for user-pinned items.
    pub explicit_pin_boost: f64,
    /// Weight assigned to normalized semantic relevance `[0.0, 1.0]`.
    pub relevance_weight: f64,
}

impl Default for AllocatorConfig {
    fn default() -> Self {
        Self {
            max_dp_buckets: 2048,
            recency_decay_lambda: 0.045,
            prefix_cache_residency_boost: 1.38,
            explicit_pin_boost: 2.25,
            relevance_weight: 0.65,
        }
    }
}

/// Multiple-choice dependency-aware knapsack allocator for context window packing.
#[derive(Debug, Clone, Default)]
pub struct KnapsackAllocator {
    config: AllocatorConfig,
}

impl KnapsackAllocator {
    /// Constructs an allocator with the provided configuration.
    pub const fn new(config: AllocatorConfig) -> Self {
        Self { config }
    }

    /// Computes base utility for a [`CandidateGroup`] prior to variant resolution scaling.
    pub fn compute_base_utility(&self, group: &CandidateGroup) -> f64 {
        let priority_norm = (group.priority.max(1) as f64) / 500.0;
        let relevance_term =
            (1.0 - self.config.relevance_weight) + self.config.relevance_weight * group.relevance_score.clamp(0.0, 1.0);
        let recency_term = if matches!(
            group.slot_kind,
            ContextSlotKind::StaticInstructions
                | ContextSlotKind::ToolSchemas
                | ContextSlotKind::PinnedProjectContext
                | ContextSlotKind::SessionSummary
        ) {
            1.0
        } else {
            (-self.config.recency_decay_lambda * (group.age_turns as f64)).exp().max(0.12)
        };

        let mut score = 100.0 * priority_norm * relevance_term * recency_term;
        if group.pinned {
            score *= self.config.explicit_pin_boost;
        }
        if group.warm_in_prefix_cache {
            score *= self.config.prefix_cache_residency_boost;
        }
        score.max(0.01)
    }

    /// Solves the multiple-choice knapsack problem across `groups` subject to `token_budget`.
    pub fn solve(
        &self,
        model_id: &str,
        token_budget: usize,
        groups: &[CandidateGroup],
    ) -> Result<KnapsackSolution> {
        if groups.is_empty() {
            return Ok(KnapsackSolution {
                token_budget,
                total_allocated_tokens: 0,
                remaining_slack_tokens: token_budget,
                total_realized_utility: 0.0,
                selected_groups_count: 0,
                downgraded_groups_count: 0,
                evicted_groups_count: 0,
                decisions: Vec::new(),
            });
        }

        // Prepare pruned, non-dominated variants sorted ascending by token_cost for each group.
        let mut prepared: Vec<PreparedGroup> = Vec::with_capacity(groups.len());
        let mut mandatory_floor_tokens = 0_usize;

        for (orig_idx, group) in groups.iter().enumerate() {
            let base_utility = self.compute_base_utility(group);
            let full_tokens = group
                .variants
                .iter()
                .map(|v| v.token_cost)
                .max()
                .unwrap_or(0);
            let pruned = prune_dominated_variants(&group.variants, base_utility);
            if group.mandatory {
                let min_cost = pruned.first().map_or(0, |v| v.token_cost);
                mandatory_floor_tokens += min_cost;
            }
            prepared.push(PreparedGroup {
                orig_idx,
                full_tokens,
                mandatory: group.mandatory,
                variants: pruned,
            });
        }

        if mandatory_floor_tokens > token_budget {
            return Err(ContextEngineError::WindowCapacityExceeded {
                model_id: model_id.to_owned(),
                mandatory_tokens: mandatory_floor_tokens,
                window_tokens: token_budget,
            });
        }

        // Determine bucket quantum `q` so `ceil(token_budget / q) <= max_dp_buckets`.
        let max_buckets = self.config.max_dp_buckets.max(64);
        let quantum = token_budget.div_ceil(max_buckets).max(1);
        let bucket_cap = token_budget / quantum;

        let n = prepared.len();
        // choice_table[i][b] stores Option<usize> (index into prepared[i].variants; None = omitted).
        let mut dp = vec![f64::NEG_INFINITY; bucket_cap + 1];
        let mut choice_table: Vec<Vec<Option<u8>>> = vec![vec![None; bucket_cap + 1]; n];
        let mut prev_bucket_table: Vec<Vec<usize>> = vec![vec![0; bucket_cap + 1]; n];
        dp[0] = 0.0;

        for (i, pgroup) in prepared.iter().enumerate() {
            let mut next_dp = vec![f64::NEG_INFINITY; bucket_cap + 1];

            // Option 0: omit group (allowed only if not mandatory and non-empty variants check)
            if !pgroup.mandatory || pgroup.variants.is_empty() {
                for b in 0..=bucket_cap {
                    if dp[b].is_finite() {
                        next_dp[b] = dp[b];
                        choice_table[i][b] = None;
                        prev_bucket_table[i][b] = b;
                    }
                }
            }

            // Options 1..=K: pick at most ONE variant from pgroup.variants (conservative ceil bucket cost)
            for (v_idx, var) in pgroup.variants.iter().enumerate() {
                if var.token_cost > token_budget {
                    continue;
                }
                let cost_buckets = var.token_cost.div_ceil(quantum);
                if cost_buckets > bucket_cap {
                    continue;
                }
                for prev_b in 0..=(bucket_cap - cost_buckets) {
                    let prev_val = dp[prev_b];
                    if !prev_val.is_finite() {
                        continue;
                    }
                    let new_b = prev_b + cost_buckets;
                    let cand_val = prev_val + var.utility;
                    if cand_val > next_dp[new_b] {
                        next_dp[new_b] = cand_val;
                        choice_table[i][new_b] = Some(v_idx as u8);
                        prev_bucket_table[i][new_b] = prev_b;
                    }
                }
            }

            // Fallback safeguard if quantized ceiling rounding pushed mandatory items slightly over bucket_cap:
            if pgroup.mandatory && next_dp.iter().all(|v| !v.is_finite()) && !pgroup.variants.is_empty() {
                for b in 0..=bucket_cap {
                    if dp[b].is_finite() {
                        let min_var = &pgroup.variants[0];
                        let clamped_b = (b + (min_var.token_cost / quantum)).min(bucket_cap);
                        if dp[b] + min_var.utility > next_dp[clamped_b] {
                            next_dp[clamped_b] = dp[b] + min_var.utility;
                            choice_table[i][clamped_b] = Some(0);
                            prev_bucket_table[i][clamped_b] = b;
                        }
                    }
                }
            }

            dp = next_dp;
        }

        // Backtrack from highest-utility reachable bucket.
        let mut best_b = 0_usize;
        let mut best_u = f64::NEG_INFINITY;
        for (b, &u) in dp.iter().enumerate() {
            if u > best_u {
                best_u = u;
                best_b = b;
            }
        }

        let mut selections: Vec<Option<usize>> = vec![None; n];
        let mut cur_b = best_b;
        for i in (0..n).rev() {
            selections[i] = choice_table[i][cur_b].map(|v| v as usize);
            cur_b = prev_bucket_table[i][cur_b];
        }

        // Exact token accounting + post-DP repair & greedy slack upgrade pass!
        self.refine_exact_budget(token_budget, groups, &prepared, &mut selections);

        // Emit decisions ordered by `canonical_order`.
        let mut decisions = Vec::with_capacity(n);
        let mut total_allocated = 0_usize;
        let mut total_utility = 0.0_f64;
        let mut selected_count = 0_usize;
        let mut downgraded_count = 0_usize;
        let mut evicted_count = 0_usize;

        for (pgroup, &sel_opt) in prepared.iter().zip(selections.iter()) {
            let group = &groups[pgroup.orig_idx];
            if let Some(v_idx) = sel_opt {
                let chosen = &pgroup.variants[v_idx];
                total_allocated += chosen.token_cost;
                total_utility += chosen.utility;
                selected_count += 1;
                if chosen.resolution != VariantResolution::Full {
                    downgraded_count += 1;
                }
                decisions.push(AllocationDecision {
                    group_id: group.group_id.clone(),
                    slot_kind: group.slot_kind,
                    canonical_order: group.canonical_order,
                    selected_resolution: Some(chosen.resolution),
                    selected_payload_tag: Some(chosen.payload_tag.clone()),
                    allocated_tokens: chosen.token_cost,
                    full_variant_tokens: pgroup.full_tokens,
                    realized_utility: chosen.utility,
                    mandatory: group.mandatory,
                });
            } else {
                evicted_count += 1;
                decisions.push(AllocationDecision {
                    group_id: group.group_id.clone(),
                    slot_kind: group.slot_kind,
                    canonical_order: group.canonical_order,
                    selected_resolution: None,
                    selected_payload_tag: None,
                    allocated_tokens: 0,
                    full_variant_tokens: pgroup.full_tokens,
                    realized_utility: 0.0,
                    mandatory: group.mandatory,
                });
            }
        }

        decisions.sort_by_key(|d| d.canonical_order);

        Ok(KnapsackSolution {
            token_budget,
            total_allocated_tokens: total_allocated,
            remaining_slack_tokens: token_budget.saturating_sub(total_allocated),
            total_realized_utility: total_utility,
            selected_groups_count: selected_count,
            downgraded_groups_count: downgraded_count,
            evicted_groups_count: evicted_count,
            decisions,
        })
    }

    fn refine_exact_budget(
        &self,
        token_budget: usize,
        _groups: &[CandidateGroup],
        prepared: &[PreparedGroup],
        selections: &mut [Option<usize>],
    ) {
        let mut exact_used: usize = prepared
            .iter()
            .zip(selections.iter())
            .map(|(pg, &sel)| sel.map_or(0, |idx| pg.variants[idx].token_cost))
            .sum();

        // 1. If clamped mandatory fallback exceeded exact budget, downgrade lowest loss-per-token items.
        while exact_used > token_budget {
            let mut best_downgrade: Option<(usize, Option<usize>, usize, f64)> = None;
            for (i, pgroup) in prepared.iter().enumerate() {
                let Some(cur_v) = selections[i] else {
                    continue;
                };
                let cur_var = &pgroup.variants[cur_v];
                if cur_v > 0 {
                    let lower_var = &pgroup.variants[cur_v - 1];
                    let saved = cur_var.token_cost.saturating_sub(lower_var.token_cost);
                    if saved > 0 {
                        let loss_ratio = (cur_var.utility - lower_var.utility) / (saved as f64);
                        if best_downgrade.is_none_or(|(_, _, _, best_r)| loss_ratio < best_r) {
                            best_downgrade = Some((i, Some(cur_v - 1), saved, loss_ratio));
                        }
                    }
                } else if !pgroup.mandatory && cur_var.token_cost > 0 {
                    let loss_ratio = cur_var.utility / (cur_var.token_cost as f64);
                    if best_downgrade.is_none_or(|(_, _, _, best_r)| loss_ratio < best_r) {
                        best_downgrade = Some((i, None, cur_var.token_cost, loss_ratio));
                    }
                }
            }

            if let Some((idx, new_choice, saved, _)) = best_downgrade {
                selections[idx] = new_choice;
                exact_used = exact_used.saturating_sub(saved);
            } else {
                break;
            }
        }

        // 2. Greedy slack reclamation: upgrade omitted/preview items using exact unquantized leftover tokens!
        loop {
            let slack = token_budget.saturating_sub(exact_used);
            if slack == 0 {
                break;
            }
            let mut best_upgrade: Option<(usize, usize, usize, f64)> = None;

            for (i, pgroup) in prepared.iter().enumerate() {
                if pgroup.variants.is_empty() {
                    continue;
                }
                match selections[i] {
                    None => {
                        for (v_idx, var) in pgroup.variants.iter().enumerate() {
                            if var.token_cost <= slack {
                                let density = var.utility / (var.token_cost.max(1) as f64);
                                if best_upgrade.is_none_or(|(_, _, _, best_d)| density > best_d) {
                                    best_upgrade = Some((i, v_idx, var.token_cost, density));
                                }
                            }
                        }
                    }
                    Some(cur_v) => {
                        for (v_idx, var) in pgroup.variants.iter().enumerate().skip(cur_v + 1) {
                            let extra_cost =
                                var.token_cost.saturating_sub(pgroup.variants[cur_v].token_cost);
                            let extra_util = var.utility - pgroup.variants[cur_v].utility;
                            if extra_cost <= slack && extra_util > 0.0 {
                                let density = extra_util / (extra_cost.max(1) as f64);
                                if best_upgrade.is_none_or(|(_, _, _, best_d)| density > best_d) {
                                    best_upgrade = Some((i, v_idx, extra_cost, density));
                                }
                            }
                        }
                    }
                }
            }

            if let Some((idx, new_v, extra_tokens, _)) = best_upgrade {
                selections[idx] = Some(new_v);
                exact_used += extra_tokens;
            } else {
                break;
            }
        }
    }
}

#[derive(Debug, Clone)]
struct PreparedVariant {
    resolution: VariantResolution,
    token_cost: usize,
    utility: f64,
    payload_tag: String,
}

#[derive(Debug, Clone)]
struct PreparedGroup {
    orig_idx: usize,
    full_tokens: usize,
    mandatory: bool,
    variants: Vec<PreparedVariant>,
}

fn prune_dominated_variants(raw: &[CandidateVariant], base_utility: f64) -> Vec<PreparedVariant> {
    let mut list: Vec<PreparedVariant> = raw
        .iter()
        .map(|v| PreparedVariant {
            resolution: v.resolution,
            token_cost: v.token_cost,
            utility: base_utility * v.utility_multiplier.max(0.01),
            payload_tag: v.payload_tag.clone(),
        })
        .collect();

    // Sort ascending by token_cost, tie-breaking by higher utility first.
    list.sort_by(|a, b| {
        a.token_cost
            .cmp(&b.token_cost)
            .then_with(|| b.utility.total_cmp(&a.utility))
    });

    let mut pareto: Vec<PreparedVariant> = Vec::with_capacity(list.len());
    for cand in list {
        if let Some(last) = pareto.last() {
            if cand.token_cost == last.token_cost || cand.utility <= last.utility {
                continue;
            }
        }
        pareto.push(cand);
    }
    pareto
}
