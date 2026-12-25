//! Declarative FinOps Policy Bundle Loader (TOML / YAML / JSON) & Historical
//! Replay Dry-Run Simulator (`FinOpsPolicySimulator`).
//!
//! Parses declarative FinOps policy manifests (custom model pricing overrides,
//! hierarchical budget rules, downgrade thresholds, burn-anomaly configs, and
//! prepaid credit lots) and simulates counterfactual policy runs against historical
//! `SpanData` traces to quantify projected cost savings and blocked-call counts
//! before enforcing new quotas in production.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::observability::attribution::AttributionTags;
use crate::observability::budget_quota::{BudgetPeriod, BudgetQuotaRule, BudgetScope};
use crate::observability::burn_anomaly::BurnDetectorConfig;
use crate::observability::commitment_ledger::{CommitmentDiscountLedger, PrepaidCreditLot};
use crate::observability::cost_calculator::{BillableUsage, NANO_USD_PER_DOLLAR};
use crate::observability::governance_engine::FinOpsGovernanceEngine;
use crate::observability::model_downgrade::{
    DowngradePolicyConfig, ModelRequestConstraints,
};
use crate::observability::pricing_registry::{ModelPricingEntry, ModelPricingRegistry};
use crate::observability::span::SpanData;
use crate::observability::token_governor::GovernorConfig;

#[derive(Debug, Error)]
pub enum FinOpsConfigError {
    #[error("failed parsing FinOps policy TOML: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("failed parsing FinOps policy YAML: {0}")]
    Yaml(#[from] serde_yaml_ng::Error),
    #[error("failed parsing FinOps policy JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid FinOps policy rule '{rule_id}': {reason}")]
    ValidationError { rule_id: String, reason: String },
}

/// Declarative budget rule entry in a TOML/YAML/JSON FinOps manifest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeclarativeQuotaSpec {
    pub id: String,
    /// Scope string: `"global"`, `"user:<name>"`, `"channel:<id>"`, `"workflow:<id>"`, `"session:<id>"`, `"subagent:<name>"`.
    pub scope: String,
    /// Period string: `"hourly"`, `"daily"`, `"weekly"`, `"monthly"`.
    pub period: String,
    pub limit_usd: f64,
    #[serde(default = "default_soft_warn")]
    pub soft_warn_ratio: f64,
    #[serde(default = "default_downgrade")]
    pub downgrade_ratio: f64,
    #[serde(default)]
    pub emergency_reserve_usd: f64,
    #[serde(default = "default_true")]
    pub hard_enforce: bool,
}

const fn default_soft_warn() -> f64 {
    0.75
}
const fn default_downgrade() -> f64 {
    0.85
}
const fn default_true() -> bool {
    true
}

impl DeclarativeQuotaSpec {
    pub fn compile(&self) -> Result<BudgetQuotaRule, FinOpsConfigError> {
        if self.id.trim().is_empty() {
            return Err(FinOpsConfigError::ValidationError {
                rule_id: "<empty>".to_owned(),
                reason: "quota id must not be empty".to_owned(),
            });
        }
        if !self.limit_usd.is_finite() || self.limit_usd < 0.0 {
            return Err(FinOpsConfigError::ValidationError {
                rule_id: self.id.clone(),
                reason: "limit_usd must be finite and non-negative".to_owned(),
            });
        }
        if self.soft_warn_ratio > self.downgrade_ratio || self.downgrade_ratio > 1.0 {
            return Err(FinOpsConfigError::ValidationError {
                rule_id: self.id.clone(),
                reason: "expected 0 <= soft_warn_ratio <= downgrade_ratio <= 1.0".to_owned(),
            });
        }
        let scope = parse_scope_str(&self.id, &self.scope)?;
        let period = parse_period_str(&self.id, &self.period)?;

        let mut rule = BudgetQuotaRule::from_usd(&self.id, scope, period, self.limit_usd)
            .with_thresholds(self.soft_warn_ratio, self.downgrade_ratio)
            .with_emergency_reserve_usd(self.emergency_reserve_usd);
        rule.hard_enforce = self.hard_enforce;
        Ok(rule)
    }
}

fn parse_scope_str(rule_id: &str, raw: &str) -> Result<BudgetScope, FinOpsConfigError> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("global") {
        return Ok(BudgetScope::Global);
    }
    let Some((prefix, target)) = trimmed.split_once(':') else {
        return Err(FinOpsConfigError::ValidationError {
            rule_id: rule_id.to_owned(),
            reason: format!("unrecognized scope '{trimmed}'"),
        });
    };
    let target = target.trim();
    if target.is_empty() {
        return Err(FinOpsConfigError::ValidationError {
            rule_id: rule_id.to_owned(),
            reason: format!("empty target in scope '{trimmed}'"),
        });
    }
    match prefix.trim().to_ascii_lowercase().as_str() {
        "user" => Ok(BudgetScope::User(target.to_owned())),
        "channel" => Ok(BudgetScope::Channel(target.to_owned())),
        "workflow" => Ok(BudgetScope::Workflow(target.to_owned())),
        "session" => Ok(BudgetScope::Session(target.to_owned())),
        "subagent" | "agent" => Ok(BudgetScope::Subagent(target.to_owned())),
        other => Err(FinOpsConfigError::ValidationError {
            rule_id: rule_id.to_owned(),
            reason: format!("unknown scope prefix '{other}'"),
        }),
    }
}

fn parse_period_str(rule_id: &str, raw: &str) -> Result<BudgetPeriod, FinOpsConfigError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "hourly" | "hour" | "1h" => Ok(BudgetPeriod::Hourly),
        "daily" | "day" | "1d" => Ok(BudgetPeriod::Daily),
        "weekly" | "week" | "7d" => Ok(BudgetPeriod::Weekly),
        "monthly" | "month" | "30d" => Ok(BudgetPeriod::Monthly),
        other => Err(FinOpsConfigError::ValidationError {
            rule_id: rule_id.to_owned(),
            reason: format!("unknown budget period '{other}'"),
        }),
    }
}

/// Top-level declarative FinOps Governance Manifest loadable from TOML, YAML, or JSON.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FinOpsPolicyManifest {
    #[serde(default)]
    pub quotas: Vec<DeclarativeQuotaSpec>,
    #[serde(default)]
    pub custom_pricing: Vec<ModelPricingEntry>,
    #[serde(default)]
    pub model_aliases: BTreeMap<String, String>,
    #[serde(default)]
    pub credit_lots: Vec<PrepaidCreditLot>,
    #[serde(default)]
    pub burn_detector: Option<BurnDetectorConfig>,
    #[serde(default)]
    pub downgrade_policy: Option<DowngradePolicyConfig>,
    #[serde(default)]
    pub governor: Option<GovernorConfig>,
}

impl FinOpsPolicyManifest {
    pub fn from_toml(raw: &str) -> Result<Self, FinOpsConfigError> {
        let m: Self = toml::from_str(raw)?;
        m.validate()?;
        Ok(m)
    }

    pub fn from_yaml(raw: &str) -> Result<Self, FinOpsConfigError> {
        let m: Self = serde_yaml_ng::from_str(raw)?;
        m.validate()?;
        Ok(m)
    }

    pub fn from_json(raw: &str) -> Result<Self, FinOpsConfigError> {
        let m: Self = serde_json::from_str(raw)?;
        m.validate()?;
        Ok(m)
    }

    pub fn validate(&self) -> Result<Vec<BudgetQuotaRule>, FinOpsConfigError> {
        let mut compiled = Vec::with_capacity(self.quotas.len());
        for q in &self.quotas {
            compiled.push(q.compile()?);
        }
        Ok(compiled)
    }

    /// Instantiate a configured `FinOpsGovernanceEngine` and `CommitmentDiscountLedger` from this manifest.
    pub fn build_engine(
        &self,
    ) -> Result<(FinOpsGovernanceEngine, CommitmentDiscountLedger), FinOpsConfigError> {
        let compiled_quotas = self.validate()?;
        let pricing = Arc::new(ModelPricingRegistry::with_builtin_catalog());
        for custom in &self.custom_pricing {
            pricing.register(custom.clone());
        }
        for (alias, target) in &self.model_aliases {
            pricing.register_alias(alias.clone(), target.clone());
        }

        let engine = FinOpsGovernanceEngine::build(
            pricing,
            self.burn_detector.unwrap_or_default(),
            self.downgrade_policy.clone().unwrap_or_default(),
            self.governor.unwrap_or_default(),
            None,
        );
        for rule in compiled_quotas {
            engine.add_budget_rule(rule);
        }

        let cud = CommitmentDiscountLedger::new();
        for lot in &self.credit_lots {
            cud.add_credit_lot(lot.clone());
        }
        Ok((engine, cud))
    }
}

/// Summary report produced by replaying historical `SpanData` through a candidate `FinOpsPolicyManifest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PolicyDryRunReport {
    pub evaluated_spans: usize,
    pub billable_spans: usize,
    pub baseline_actual_nano_usd: u64,
    pub simulated_policy_nano_usd: u64,
    pub simulated_amortized_nano_usd: u64,
    pub projected_savings_nano_usd: i64,
    pub projected_savings_usd: f64,
    pub downgraded_call_count: usize,
    pub blocked_call_count: usize,
    pub anomaly_alerts_fired: usize,
    pub downgrades_by_transition: BTreeMap<String, usize>,
}

/// Counterfactual simulator replaying historical trace spans against a candidate FinOps policy manifest.
#[derive(Debug, Default, Clone, Copy)]
pub struct FinOpsPolicySimulator;

impl FinOpsPolicySimulator {
    /// Replay `historical_spans` in chronological order against `manifest` and quantify counterfactual impact.
    pub fn simulate(
        manifest: &FinOpsPolicyManifest,
        historical_spans: &[SpanData],
    ) -> Result<PolicyDryRunReport, FinOpsConfigError> {
        let (engine, cud) = manifest.build_engine()?;
        let mut sorted: Vec<&SpanData> = historical_spans.iter().collect();
        sorted.sort_by_key(|s| s.start_time_unix_nano);

        let mut billable_spans = 0usize;
        let mut baseline_actual_nano_usd = 0u64;
        let mut simulated_policy_nano_usd = 0u64;
        let mut simulated_amortized_nano_usd = 0u64;
        let mut downgraded_call_count = 0usize;
        let mut blocked_call_count = 0usize;
        let mut anomaly_alerts_fired = 0usize;
        let mut downgrades_by_transition: BTreeMap<String, usize> = BTreeMap::new();

        for span in sorted {
            let summary = span.extract_genai_summary();
            let Some(ref orig_model) = summary.model else {
                continue;
            };
            let usage = BillableUsage::from_span(span);
            let Some(orig_cost) = engine.calculator.calculate(orig_model, &usage) else {
                continue;
            };
            billable_spans += 1;
            baseline_actual_nano_usd =
                baseline_actual_nano_usd.saturating_add(orig_cost.total_nano_usd);

            let tags = AttributionTags::from_span(span);
            let constraints = ModelRequestConstraints {
                estimated_prompt_tokens: usage.tokens.input_tokens,
                requires_audio: usage.audio_input_tokens > 0 || usage.audio_output_tokens > 0,
                requires_vision_or_images: usage.image_count > 0,
                ..Default::default()
            };

            let plan = engine.authorize_request(
                orig_model,
                tags,
                &constraints,
                usage.tokens.output_tokens,
                span.start_time_unix_nano,
            );

            match plan {
                Err(_) => {
                    blocked_call_count += 1;
                }
                Ok(p) => {
                    let mut sim_span = span.clone();
                    if p.routing.was_downgraded() {
                        downgraded_call_count += 1;
                        let edge = format!("{} -> {}", orig_model, p.routing.selected_model);
                        *downgrades_by_transition.entry(edge).or_insert(0) += 1;
                        sim_span.attributes.insert(
                            "gen_ai.request.model".to_owned(),
                            crate::observability::semconv::AttributeValue::from(
                                p.routing.selected_model.as_str(),
                            ),
                        );
                        sim_span.attributes.remove("gen_ai.response.model");
                    }
                    let sim_cost = engine
                        .calculator
                        .calculate(&p.routing.selected_model, &usage)
                        .unwrap_or(orig_cost);
                    simulated_policy_nano_usd =
                        simulated_policy_nano_usd.saturating_add(sim_cost.total_nano_usd);

                    let alloc = cud.allocate_spend(
                        &sim_cost.provider,
                        sim_cost.total_nano_usd,
                        span.end_time_unix_nano,
                    );
                    simulated_amortized_nano_usd =
                        simulated_amortized_nano_usd.saturating_add(alloc.amortized_net_nano_usd);

                    if let Some(outcome) =
                        engine.record_completed_span(&sim_span, Some(p.lease.lease_id))
                    {
                        anomaly_alerts_fired += outcome.triggered_anomalies.len();
                    }
                }
            }
        }

        let savings_nano =
            (baseline_actual_nano_usd as i64) - (simulated_amortized_nano_usd as i64);
        Ok(PolicyDryRunReport {
            evaluated_spans: historical_spans.len(),
            billable_spans,
            baseline_actual_nano_usd,
            simulated_policy_nano_usd,
            simulated_amortized_nano_usd,
            projected_savings_nano_usd: savings_nano,
            projected_savings_usd: (savings_nano as f64) / (NANO_USD_PER_DOLLAR as f64),
            downgraded_call_count,
            blocked_call_count,
            anomaly_alerts_fired,
            downgrades_by_transition,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::collector::TraceCollector;
    use crate::observability::semconv::{
        ChatSpanAttributes, GEN_AI_USER_ID, GenAiSystem, GenAiTokenUsage,
    };

    #[test]
    fn toml_policy_manifest_parses_and_dry_run_simulates_downgrade_savings() {
        let toml_doc = r#"
[[quotas]]
id = "frank-daily"
scope = "user:frank"
period = "daily"
limit_usd = 0.25
soft_warn_ratio = 0.50
downgrade_ratio = 0.60
hard_enforce = true
"#;
        let manifest = FinOpsPolicyManifest::from_toml(toml_doc).expect("valid TOML policy");
        let collector = TraceCollector::default();

        // Build 3 historical claude-opus-4-1 calls ($0.18 each = $0.54 baseline)
        let mut history = Vec::new();
        for idx in 0..3u64 {
            let mut chat = ChatSpanAttributes::new(GenAiSystem::Anthropic, "claude-opus-4-1");
            chat.usage = Some(GenAiTokenUsage::new(2_000, 2_000));
            let s = collector.start_span_at(
                "gen_ai.chat claude-opus-4-1",
                crate::observability::span::SpanKind::Client,
                None,
                chat.to_attribute_map(),
                Vec::new(),
                1_000 + idx * 1_000,
            );
            s.set_attribute(GEN_AI_USER_ID, "frank");
            history.push(s.end_at(1_500 + idx * 1_000).unwrap());
        }

        let report = FinOpsPolicySimulator::simulate(&manifest, &history).unwrap();
        assert_eq!(report.billable_spans, 3);
        assert!(report.downgraded_call_count >= 1);
        assert!(report.projected_savings_nano_usd > 0);
    }
}
