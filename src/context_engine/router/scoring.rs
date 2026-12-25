//! Multi-Objective Pareto Candidate Scorer with KV-Cache Session Affinity.
//!
//! Filters [`ModelEndpoint`] candidates against hard turn constraints (modalities, context window,
//! strict JSON Schema support, tool calling, circuit-breaker admissibility, per-turn USD ceiling)
//! and ranks survivors by composite utility balancing quality alignment, warm KV-cache prefix
//! savings, live EWMA TTFT/throughput, and reliability.

use serde::{Deserialize, Serialize};

use crate::context_engine::types::ProviderFamily;

use super::catalog::{ModelCatalog, ModelEndpoint, ModelTier};
use super::classifier::{LatencySensitivity, QueryClassification};
use super::health::{EndpointHealthRegistry, EndpointHealthSnapshot};

/// Session KV-cache affinity context passed into [`CandidateScorer`] so mid-session model
/// selection accounts for warm cached prefix tokens already resident on a specific endpoint.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCacheAffinity {
    pub warm_provider: Option<ProviderFamily>,
    pub warm_model_id: Option<String>,
    pub warm_prefix_tokens: usize,
}

/// Per-turn routing constraints and budget caps.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutingConstraints {
    pub required_prompt_tokens: usize,
    pub expected_output_tokens: usize,
    pub max_cost_usd: Option<f64>,
    pub max_ttft_slo_ms: Option<f64>,
    pub minimum_tier: Option<ModelTier>,
    pub maximum_tier: Option<ModelTier>,
    pub preferred_provider: Option<ProviderFamily>,
    pub excluded_providers: Vec<ProviderFamily>,
    pub cache_affinity: SessionCacheAffinity,
    pub latency_sensitivity: LatencySensitivity,
}

impl Default for RoutingConstraints {
    fn default() -> Self {
        Self {
            required_prompt_tokens: 4_000,
            expected_output_tokens: 1_024,
            max_cost_usd: None,
            max_ttft_slo_ms: None,
            minimum_tier: None,
            maximum_tier: None,
            preferred_provider: None,
            excluded_providers: Vec::new(),
            cache_affinity: SessionCacheAffinity::default(),
            latency_sensitivity: LatencySensitivity::StandardAgentTurn,
        }
    }
}

/// Reason a candidate endpoint was eliminated during hard-constraint filtering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectionReason {
    ProviderExcluded,
    CircuitBreakerOpen,
    MissingRequiredModality,
    ContextWindowTooSmall { available: usize, required: usize },
    ToolsUnsupported,
    StrictJsonSchemaUnsupported,
    BelowMinimumTier,
    AboveMaximumTier,
    ExceedsMaxTurnCostUsd,
    ExceedsTtftSlo,
}

/// Weights trading off quality, USD cost, live latency, reliability, and KV-cache stickiness.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoringWeights {
    pub quality_weight: f64,
    pub tier_fit_weight: f64,
    pub cost_penalty_weight: f64,
    pub latency_penalty_weight: f64,
    pub reliability_penalty_weight: f64,
    pub cache_affinity_bonus: f64,
    pub preferred_provider_bonus: f64,
}

impl Default for ScoringWeights {
    fn default() -> Self {
        Self {
            quality_weight: 38.0,
            tier_fit_weight: 30.0,
            cost_penalty_weight: 18.0,
            latency_penalty_weight: 16.0,
            reliability_penalty_weight: 45.0,
            cache_affinity_bonus: 9.5,
            preferred_provider_bonus: 4.0,
        }
    }
}

/// Ranked survivor emitted by [`CandidateScorer::score_candidates`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoredCandidate {
    pub endpoint: ModelEndpoint,
    pub health: EndpointHealthSnapshot,
    pub total_utility: f64,
    pub estimated_cost_usd: f64,
    pub has_warm_kv_cache: bool,
    pub quality_component: f64,
    pub tier_fit_component: f64,
    pub cost_penalty_component: f64,
    pub latency_penalty_component: f64,
    pub reliability_penalty_component: f64,
}

/// Complete scoring evaluation including ranked survivors and rejected endpoint diagnostics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateScoringReport {
    pub ranked: Vec<ScoredCandidate>,
    pub rejected: Vec<(String, RejectionReason)>,
}

/// Multi-objective Pareto scorer ranking [`ModelCatalog`] endpoints for a classified turn.
#[derive(Debug, Clone, Default)]
pub struct CandidateScorer {
    weights: ScoringWeights,
}

impl CandidateScorer {
    /// Creates a [`CandidateScorer`] with custom weights.
    pub const fn new(weights: ScoringWeights) -> Self {
        Self { weights }
    }

    /// Filters and ranks all enabled endpoints in `catalog` at `now_ms`.
    pub fn score_candidates(
        &self,
        catalog: &ModelCatalog,
        health_registry: &mut EndpointHealthRegistry,
        classification: &QueryClassification,
        constraints: &RoutingConstraints,
        now_ms: u64,
    ) -> CandidateScoringReport {
        let mut ranked = Vec::new();
        let mut rejected = Vec::new();

        let total_needed_window = constraints
            .required_prompt_tokens
            .saturating_add(constraints.expected_output_tokens);

        for ep in catalog.enabled_endpoints() {
            if constraints.excluded_providers.contains(&ep.provider) {
                rejected.push((ep.endpoint_id.clone(), RejectionReason::ProviderExcluded));
                continue;
            }
            if let Some(min_t) = constraints.minimum_tier {
                if ep.tier < min_t {
                    rejected.push((ep.endpoint_id.clone(), RejectionReason::BelowMinimumTier));
                    continue;
                }
            }
            if let Some(max_t) = constraints.maximum_tier {
                if ep.tier > max_t {
                    rejected.push((ep.endpoint_id.clone(), RejectionReason::AboveMaximumTier));
                    continue;
                }
            }
            if !classification
                .required_modalities
                .is_subset(&ep.capabilities.modalities)
            {
                rejected.push((
                    ep.endpoint_id.clone(),
                    RejectionReason::MissingRequiredModality,
                ));
                continue;
            }
            if total_needed_window > ep.capabilities.max_context_tokens {
                rejected.push((
                    ep.endpoint_id.clone(),
                    RejectionReason::ContextWindowTooSmall {
                        available: ep.capabilities.max_context_tokens,
                        required: total_needed_window,
                    },
                ));
                continue;
            }
            if classification.requires_tools && !ep.capabilities.supports_tools {
                rejected.push((ep.endpoint_id.clone(), RejectionReason::ToolsUnsupported));
                continue;
            }
            if classification.requires_strict_json_schema
                && !ep.capabilities.supports_strict_json_schema
            {
                rejected.push((
                    ep.endpoint_id.clone(),
                    RejectionReason::StrictJsonSchemaUnsupported,
                ));
                continue;
            }
            if !health_registry.check_admissible(&ep.endpoint_id, now_ms) {
                rejected.push((ep.endpoint_id.clone(), RejectionReason::CircuitBreakerOpen));
                continue;
            }

            let health = health_registry.snapshot(
                &ep.endpoint_id,
                ep.capabilities.baseline_ttft_ms,
                ep.capabilities.baseline_tokens_per_sec,
                now_ms,
            );

            if let Some(max_ttft) = constraints.max_ttft_slo_ms {
                if health.ewma_ttft_ms > max_ttft {
                    rejected.push((ep.endpoint_id.clone(), RejectionReason::ExceedsTtftSlo));
                    continue;
                }
            }

            let has_warm_kv_cache = constraints.cache_affinity.warm_prefix_tokens > 0
                && constraints.cache_affinity.warm_provider == Some(ep.provider)
                && constraints
                    .cache_affinity
                    .warm_model_id
                    .as_deref()
                    .is_some_and(|m| m == ep.model_id);

            let warm_tokens = if has_warm_kv_cache {
                constraints
                    .cache_affinity
                    .warm_prefix_tokens
                    .min(constraints.required_prompt_tokens)
            } else {
                0
            };
            let cold_tokens = constraints.required_prompt_tokens.saturating_sub(warm_tokens);
            let est_cost_usd = ep.pricing.estimate_turn_cost_usd(
                warm_tokens,
                cold_tokens,
                constraints.expected_output_tokens,
                0,
            );

            if let Some(max_usd) = constraints.max_cost_usd {
                if est_cost_usd > max_usd {
                    rejected.push((
                        ep.endpoint_id.clone(),
                        RejectionReason::ExceedsMaxTurnCostUsd,
                    ));
                    continue;
                }
            }

            // Compute multi-objective utility components:
            let quality_component = ep.capabilities.quality_prior * self.weights.quality_weight;

            let target_ord = classification.recommended_tier.ordinal() as i32;
            let cand_ord = ep.tier.ordinal() as i32;
            let tier_diff = cand_ord - target_ord;
            let tier_fit_raw = if tier_diff == 0 {
                1.0
            } else if tier_diff < 0 {
                // Strongly penalize under-capable tiers on complex tasks!
                1.0 - (tier_diff.abs() as f64) * 0.65
            } else {
                // Mildly penalize over-provisioning a slow reasoning/frontier model on a trivial query.
                1.0 - (tier_diff as f64) * 0.24
            };
            let tier_fit_component = tier_fit_raw * self.weights.tier_fit_weight;

            // Logarithmic/saturating USD cost penalty scaled by inverse complexity (cheaper matters more on easy turns).
            let cost_sensitivity = 1.35 - 0.65 * classification.complexity_score;
            let normalized_cost = (est_cost_usd / 0.05).ln_1p().min(3.5);
            let cost_penalty_component =
                normalized_cost * cost_sensitivity * self.weights.cost_penalty_weight;

            let slo_ref = constraints.latency_sensitivity.default_ttft_slo_ms();
            let ttft_ratio = (health.ewma_ttft_ms / slo_ref).min(3.5);
            let latency_urgency_factor = 0.45 + 1.10 * classification.latency_urgency;
            let latency_penalty_component =
                ttft_ratio * latency_urgency_factor * self.weights.latency_penalty_weight;

            let reliability_penalty_component = (health.ewma_error_rate
                + 0.6 * health.ewma_rate_limit_rate)
                * self.weights.reliability_penalty_weight;

            let mut total_utility = quality_component + tier_fit_component
                - cost_penalty_component
                - latency_penalty_component
                - reliability_penalty_component;

            if has_warm_kv_cache {
                let warm_share =
                    (warm_tokens as f64) / (constraints.required_prompt_tokens.max(1) as f64);
                total_utility += self.weights.cache_affinity_bonus * warm_share;
            }
            if constraints.preferred_provider == Some(ep.provider) {
                total_utility += self.weights.preferred_provider_bonus;
            }

            ranked.push(ScoredCandidate {
                endpoint: ep.clone(),
                health,
                total_utility,
                estimated_cost_usd: est_cost_usd,
                has_warm_kv_cache,
                quality_component,
                tier_fit_component,
                cost_penalty_component,
                latency_penalty_component,
                reliability_penalty_component,
            });
        }

        ranked.sort_by(|a, b| {
            b.total_utility
                .total_cmp(&a.total_utility)
                .then_with(|| a.endpoint.endpoint_id.cmp(&b.endpoint.endpoint_id))
        });

        CandidateScoringReport { ranked, rejected }
    }
}
