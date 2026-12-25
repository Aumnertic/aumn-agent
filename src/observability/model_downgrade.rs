//! Automatic FinOps Model-Tier Downgrade Policy Engine.
//!
//! Dynamically routes or downgrades requested models (`Frontier -> Balanced -> Economy -> Local`)
//! when hierarchical budget utilization crosses soft/downgrade thresholds or when
//! burn-rate anomalies fire, while honoring task capability constraints (reasoning,
//! vision/audio, minimum context window, and explicit pinned-model overrides).

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::observability::budget_quota::{HierarchicalQuotaVerdict, QuotaAction};
use crate::observability::burn_anomaly::AnomalySeverity;
use crate::observability::pricing_registry::{ModelPricingEntry, ModelPricingRegistry, ModelTier};

/// Capability requirements of an upcoming LLM invocation so downgrade routing never picks an incompatible model.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ModelRequestConstraints {
    pub estimated_prompt_tokens: u64,
    pub requires_deep_reasoning: bool,
    pub requires_vision_or_images: bool,
    pub requires_audio: bool,
    pub prefer_same_provider: bool,
    /// When `true`, caller explicitly pinned the model; downgrades are suppressed unless hard-blocked.
    pub pinned_no_downgrade: bool,
}

/// Reason explaining why a model selection was kept, downgraded, or rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DowngradeReason {
    WithinBudgetKeepOriginal,
    PinnedModelOverride,
    QuotaThresholdDowngrade {
        trigger_rule: Option<String>,
        utilization_bps: u32,
    },
    BurnAnomalyDowngrade {
        severity: AnomalySeverity,
    },
    ContextWindowFallback,
    HardQuotaBlocked {
        trigger_rule: Option<String>,
    },
}

/// Output routing decision produced by `ModelDowngradePolicyEngine`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelRoutingDecision {
    pub allowed: bool,
    pub requested_model: String,
    pub selected_model: String,
    pub original_tier: Option<ModelTier>,
    pub selected_tier: Option<ModelTier>,
    pub steps_downgraded: u8,
    pub estimated_savings_ratio: f64,
    pub reason: DowngradeReason,
}

impl ModelRoutingDecision {
    pub fn was_downgraded(&self) -> bool {
        self.allowed && self.selected_model != self.requested_model && self.steps_downgraded > 0
    }
}

/// Configurable policy thresholds mapping utilization & anomaly severity to downgrade steps.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DowngradePolicyConfig {
    /// Utilization ratio (`0.0..=1.0`) triggering a 1-tier downgrade (e.g. `Frontier -> Balanced`).
    pub single_step_utilization: f64,
    /// Utilization ratio (`0.0..=1.0`) triggering a 2-tier aggressive downgrade (e.g. `Frontier -> Economy`).
    pub aggressive_step_utilization: f64,
    /// Minimum `ModelTier` floor below which automatic downgrades will not descend (default `Economy`).
    pub minimum_auto_tier: ModelTier,
    /// Explicit custom downgrade chains overriding registry `fallback_downgrade_model` edges.
    pub custom_fallback_edges: BTreeMap<String, String>,
}

impl Default for DowngradePolicyConfig {
    fn default() -> Self {
        Self {
            single_step_utilization: 0.80,
            aggressive_step_utilization: 0.93,
            minimum_auto_tier: ModelTier::Economy,
            custom_fallback_edges: BTreeMap::new(),
        }
    }
}

/// Automatic FinOps Model-Tier Downgrade Policy Engine.
#[derive(Debug, Clone)]
pub struct ModelDowngradePolicyEngine {
    registry: Arc<ModelPricingRegistry>,
    config: DowngradePolicyConfig,
}

impl Default for ModelDowngradePolicyEngine {
    fn default() -> Self {
        Self::new(
            Arc::new(ModelPricingRegistry::with_builtin_catalog()),
            DowngradePolicyConfig::default(),
        )
    }
}

impl ModelDowngradePolicyEngine {
    pub fn new(registry: Arc<ModelPricingRegistry>, config: DowngradePolicyConfig) -> Self {
        Self { registry, config }
    }

    pub fn config(&self) -> &DowngradePolicyConfig {
        &self.config
    }

    /// Decide whether to allow `requested_model` as-is, downgrade it 1 or 2 tiers, or block on hard quota.
    pub fn decide(
        &self,
        requested_model: &str,
        constraints: &ModelRequestConstraints,
        quota_verdict: &HierarchicalQuotaVerdict,
        anomaly_severity: AnomalySeverity,
    ) -> ModelRoutingDecision {
        let orig_entry = self.registry.resolve(requested_model);
        let orig_tier = orig_entry.as_ref().map(|e| e.tier);

        if quota_verdict.action == QuotaAction::BlockHardLimit {
            return ModelRoutingDecision {
                allowed: false,
                requested_model: requested_model.to_owned(),
                selected_model: requested_model.to_owned(),
                original_tier: orig_tier,
                selected_tier: orig_tier,
                steps_downgraded: 0,
                estimated_savings_ratio: 0.0,
                reason: DowngradeReason::HardQuotaBlocked {
                    trigger_rule: quota_verdict.most_restrictive_rule.clone(),
                },
            };
        }

        if constraints.pinned_no_downgrade {
            return ModelRoutingDecision {
                allowed: true,
                requested_model: requested_model.to_owned(),
                selected_model: requested_model.to_owned(),
                original_tier: orig_tier,
                selected_tier: orig_tier,
                steps_downgraded: 0,
                estimated_savings_ratio: 0.0,
                reason: DowngradeReason::PinnedModelOverride,
            };
        }

        let util = quota_verdict.max_utilization_ratio;
        let quota_steps = if util >= self.config.aggressive_step_utilization {
            2u8
        } else if quota_verdict.action == QuotaAction::DowngradeModel
            || util >= self.config.single_step_utilization
        {
            1u8
        } else {
            0u8
        };

        let anomaly_steps = match anomaly_severity {
            AnomalySeverity::Critical => 2u8,
            AnomalySeverity::High => 1u8,
            AnomalySeverity::Elevated | AnomalySeverity::Normal => 0u8,
        };

        let desired_steps = quota_steps.max(anomaly_steps);
        let Some(ref start_entry) = orig_entry else {
            return ModelRoutingDecision {
                allowed: true,
                requested_model: requested_model.to_owned(),
                selected_model: requested_model.to_owned(),
                original_tier: None,
                selected_tier: None,
                steps_downgraded: 0,
                estimated_savings_ratio: 0.0,
                reason: DowngradeReason::WithinBudgetKeepOriginal,
            };
        };

        if desired_steps == 0 {
            return ModelRoutingDecision {
                allowed: true,
                requested_model: requested_model.to_owned(),
                selected_model: requested_model.to_owned(),
                original_tier: Some(start_entry.tier),
                selected_tier: Some(start_entry.tier),
                steps_downgraded: 0,
                estimated_savings_ratio: 0.0,
                reason: DowngradeReason::WithinBudgetKeepOriginal,
            };
        }

        let (chosen_entry, actual_steps) =
            self.walk_downgrade_chain(start_entry, desired_steps, constraints);

        let reason = if anomaly_steps > quota_steps {
            DowngradeReason::BurnAnomalyDowngrade {
                severity: anomaly_severity,
            }
        } else {
            DowngradeReason::QuotaThresholdDowngrade {
                trigger_rule: quota_verdict.most_restrictive_rule.clone(),
                utilization_bps: (util * 10_000.0).round().clamp(0.0, 999_999.0) as u32,
            }
        };

        let orig_blended = blended_rate(start_entry);
        let new_blended = blended_rate(&chosen_entry);
        let savings = if orig_blended > 0.0 && new_blended <= orig_blended {
            1.0 - (new_blended / orig_blended)
        } else {
            0.0
        };

        let selected_model = if actual_steps == 0 {
            requested_model.to_owned()
        } else {
            chosen_entry.model_id.clone()
        };

        ModelRoutingDecision {
            allowed: true,
            requested_model: requested_model.to_owned(),
            selected_model,
            original_tier: Some(start_entry.tier),
            selected_tier: Some(chosen_entry.tier),
            steps_downgraded: actual_steps,
            estimated_savings_ratio: savings,
            reason,
        }
    }

    fn walk_downgrade_chain(
        &self,
        start: &ModelPricingEntry,
        desired_steps: u8,
        constraints: &ModelRequestConstraints,
    ) -> (ModelPricingEntry, u8) {
        let floor_tier = if constraints.requires_deep_reasoning {
            self.config.minimum_auto_tier.max(ModelTier::Balanced)
        } else {
            self.config.minimum_auto_tier
        };

        let mut current = start.clone();
        let mut steps_taken = 0u8;

        while steps_taken < desired_steps {
            let next_candidate = self
                .config
                .custom_fallback_edges
                .get(&current.model_id)
                .and_then(|id| self.registry.resolve(id))
                .or_else(|| {
                    current
                        .fallback_downgrade_model
                        .as_deref()
                        .and_then(|id| self.registry.resolve(id))
                })
                .or_else(|| self.find_cheaper_compatible_peer(&current, floor_tier, constraints));

            let Some(next) = next_candidate else {
                break;
            };
            if next.tier < floor_tier || !satisfies_constraints(&next, constraints) {
                break;
            }
            if blended_rate(&next) >= blended_rate(&current) {
                break;
            }
            current = next;
            steps_taken += 1;
        }
        (current, steps_taken)
    }

    fn find_cheaper_compatible_peer(
        &self,
        current: &ModelPricingEntry,
        floor_tier: ModelTier,
        constraints: &ModelRequestConstraints,
    ) -> Option<ModelPricingEntry> {
        let target_tier = current.tier.downgrade_one()?;
        if target_tier < floor_tier {
            return None;
        }
        let all = self.registry.all_entries();
        all.into_iter()
            .filter(|cand| {
                cand.tier == target_tier
                    && (!constraints.prefer_same_provider || cand.provider == current.provider)
                    && satisfies_constraints(cand, constraints)
                    && cand.output_usd_per_mtok > 0.0
            })
            .min_by(|a, b| {
                blended_rate(a)
                    .partial_cmp(&blended_rate(b))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    }
}

fn satisfies_constraints(entry: &ModelPricingEntry, c: &ModelRequestConstraints) -> bool {
    if c.estimated_prompt_tokens > entry.max_context_tokens {
        return false;
    }
    if c.requires_vision_or_images && entry.image_usd_per_unit <= 0.0 && entry.tier < ModelTier::Balanced {
        return false;
    }
    if c.requires_audio && entry.audio_input_usd_per_mtok <= 0.0 {
        return false;
    }
    true
}

/// Weighted 3:1 input-to-output blended rate per million tokens for cost savings comparison.
fn blended_rate(entry: &ModelPricingEntry) -> f64 {
    0.75 * entry.input_usd_per_mtok + 0.25 * entry.output_usd_per_mtok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_downgrade_engine_steps_down_claude_and_openai_under_budget_pressure() {
        let engine = ModelDowngradePolicyEngine::default();
        let verdict = HierarchicalQuotaVerdict {
            action: QuotaAction::DowngradeModel,
            most_restrictive_rule: Some("team-daily".to_owned()),
            max_utilization_ratio: 0.95, // >= 0.93 -> 2 steps desired!
            min_remaining_nano_usd: 50_000_000,
            matched_evaluations: Vec::new(),
        };

        // claude-opus-4-1 (Frontier) -> 2 steps -> claude-sonnet-4 -> claude-haiku-3-5 (Economy)
        let decision = engine.decide(
            "claude-opus-4-1",
            &ModelRequestConstraints::default(),
            &verdict,
            AnomalySeverity::Normal,
        );
        assert!(decision.allowed);
        assert!(decision.was_downgraded());
        assert_eq!(decision.selected_model, "claude-haiku-3-5");
        assert_eq!(decision.steps_downgraded, 2);
        assert!(decision.estimated_savings_ratio > 0.90);

        // Deep reasoning constraint holds floor at Balanced (claude-sonnet-4)
        let reasoning_decision = engine.decide(
            "claude-opus-4-1",
            &ModelRequestConstraints {
                requires_deep_reasoning: true,
                ..Default::default()
            },
            &verdict,
            AnomalySeverity::Normal,
        );
        assert_eq!(reasoning_decision.selected_model, "claude-sonnet-4");
    }
}
