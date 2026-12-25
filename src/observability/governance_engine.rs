//! Unified Multi-Provider FinOps Cost Governance Engine (`FinOpsGovernanceEngine`).
//!
//! Coordinates pre-flight model-tier routing, concurrent token reservation leases,
//! hierarchical budget enforcement, EWMA/Z-score burn-rate anomaly detection,
//! prompt-cache ROI analysis, and persistent SQLite + in-memory attribution via
//! a single `SpanProcessor`-compatible control plane.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::observability::attribution::{
    AttributedCostEvent, AttributionLedger, AttributionTags,
};
use crate::observability::budget_quota::{
    BudgetQuotaRule, HierarchicalBudgetManager, HierarchicalQuotaVerdict,
};
use crate::observability::burn_anomaly::{
    AnomalySeverity, BurnAnomalyAlert, BurnDetectorConfig, BurnRateAnomalyDetector,
};
use crate::observability::cache_efficiency::CacheEfficiencyAnalyzer;
use crate::observability::collector::SpanProcessor;
use crate::observability::cost_calculator::FinOpsCostCalculator;
use crate::observability::cost_forecast::{FinOpsCostForecaster, SpendForecastReport};
use crate::observability::finops_report::{FinOpsExecutiveReport, FinOpsReportGenerator};
use crate::observability::finops_store::SqliteFinOpsStore;
use crate::observability::ids::now_unix_ns;
use crate::observability::model_downgrade::{
    DowngradePolicyConfig, ModelDowngradePolicyEngine, ModelRequestConstraints,
    ModelRoutingDecision,
};
use crate::observability::pricing_registry::ModelPricingRegistry;
use crate::observability::span::SpanData;
use crate::observability::token_governor::{
    AdmissionRejection, BudgetLease, GovernorConfig, TokenAdmissionGovernor,
};

/// Pre-flight request plan combining selected/downgraded model and an active `BudgetLease`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreFlightGovernancePlan {
    pub routing: ModelRoutingDecision,
    pub lease: BudgetLease,
    pub quota_verdict: HierarchicalQuotaVerdict,
    pub active_anomaly_severity: AnomalySeverity,
}

/// Post-span outcome emitted after accounting a completed `SpanData` through FinOps governance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PostSpanGovernanceOutcome {
    pub cost_event: AttributedCostEvent,
    pub quota_verdict: HierarchicalQuotaVerdict,
    pub triggered_anomalies: Vec<BurnAnomalyAlert>,
}

/// Unified Multi-Provider FinOps Token & Cost Governance Engine.
#[derive(Debug)]
pub struct FinOpsGovernanceEngine {
    pub pricing: Arc<ModelPricingRegistry>,
    pub calculator: FinOpsCostCalculator,
    pub ledger: Arc<AttributionLedger>,
    pub budgets: Arc<HierarchicalBudgetManager>,
    pub anomaly_detector: Arc<BurnRateAnomalyDetector>,
    pub downgrade_engine: ModelDowngradePolicyEngine,
    pub governor: TokenAdmissionGovernor,
    pub cache_analyzer: Arc<CacheEfficiencyAnalyzer>,
    pub forecaster: FinOpsCostForecaster,
    pub store: Option<SqliteFinOpsStore>,
    last_anomaly_by_stream: Mutex<BTreeMap<String, AnomalySeverity>>,
}

impl Default for FinOpsGovernanceEngine {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl FinOpsGovernanceEngine {
    pub fn in_memory() -> Self {
        let pricing = Arc::new(ModelPricingRegistry::with_builtin_catalog());
        let calculator = FinOpsCostCalculator::new(Arc::clone(&pricing));
        let store = SqliteFinOpsStore::open_in_memory(calculator.clone()).ok();
        Self::build(
            pricing,
            BurnDetectorConfig::default(),
            DowngradePolicyConfig::default(),
            GovernorConfig::default(),
            store,
        )
    }

    pub fn build(
        pricing: Arc<ModelPricingRegistry>,
        burn_cfg: BurnDetectorConfig,
        downgrade_cfg: DowngradePolicyConfig,
        governor_cfg: GovernorConfig,
        store: Option<SqliteFinOpsStore>,
    ) -> Self {
        let calculator = FinOpsCostCalculator::new(Arc::clone(&pricing));
        let ledger = Arc::new(AttributionLedger::new(calculator.clone(), 4096));
        let budgets = Arc::new(HierarchicalBudgetManager::new());
        let anomaly_detector = Arc::new(BurnRateAnomalyDetector::new(burn_cfg, 256));
        let downgrade_engine =
            ModelDowngradePolicyEngine::new(Arc::clone(&pricing), downgrade_cfg);
        let governor = TokenAdmissionGovernor::new(
            governor_cfg,
            calculator.clone(),
            Arc::clone(&budgets),
        );
        let cache_analyzer = Arc::new(CacheEfficiencyAnalyzer::new());

        Self {
            pricing,
            calculator,
            ledger,
            budgets,
            anomaly_detector,
            downgrade_engine,
            governor,
            cache_analyzer,
            forecaster: FinOpsCostForecaster::default(),
            store,
            last_anomaly_by_stream: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn add_budget_rule(&self, rule: BudgetQuotaRule) {
        self.budgets.upsert_rule(rule);
    }

    /// Perform pre-flight admission: evaluate hierarchical budget state, check active burn anomalies,
    /// apply automatic model-tier downgrade if needed, and acquire a reservation lease for the selected model.
    pub fn authorize_request(
        &self,
        requested_model: &str,
        tags: AttributionTags,
        constraints: &ModelRequestConstraints,
        max_output_tokens: u64,
        now_ns: u64,
    ) -> Result<PreFlightGovernancePlan, AdmissionRejection> {
        let active_anomaly = self.max_active_anomaly_for(&tags);
        let quota_verdict = self.budgets.evaluate(&tags, 0, now_ns, false);

        let routing = self.downgrade_engine.decide(
            requested_model,
            constraints,
            &quota_verdict,
            active_anomaly,
        );

        if !routing.allowed {
            return Err(AdmissionRejection::QuotaExceeded {
                rule_id: quota_verdict
                    .most_restrictive_rule
                    .unwrap_or_else(|| "hard_quota".to_owned()),
                remaining_nano_usd: quota_verdict.min_remaining_nano_usd,
                requested_nano_usd: 0,
            });
        }

        let lease = self.governor.try_acquire_lease(
            &routing.selected_model,
            tags,
            constraints.estimated_prompt_tokens,
            max_output_tokens,
            now_ns,
        )?;

        Ok(PreFlightGovernancePlan {
            routing,
            lease,
            quota_verdict,
            active_anomaly_severity: active_anomaly,
        })
    }

    /// Reconcile a finished `SpanData` (optionally releasing `lease_id`), updating attribution,
    /// hierarchical budgets, EWMA/Z-score burn anomaly streams, cache analyzer, and SQLite store.
    pub fn record_completed_span(
        &self,
        span: &SpanData,
        lease_id: Option<u64>,
    ) -> Option<PostSpanGovernanceOutcome> {
        let event = self.ledger.record_span(span)?;
        let ts = event.timestamp_unix_nano;
        let spend = event.cost.total_nano_usd;

        let quota_verdict = match lease_id {
            Some(id) if self.governor.commit_lease(id, spend, ts) => {
                self.budgets.evaluate(&event.tags, 0, ts, false)
            }
            _ => self.budgets.record_spend(&event.tags, spend, ts),
        };

        self.cache_analyzer.observe_event(&event);
        if let Some(ref st) = self.store {
            let _ = st.insert_event(&event);
        }

        let mut stream_keys = vec!["global".to_owned()];
        if let Some(ref u) = event.tags.user {
            stream_keys.push(format!("user:{u}"));
        }
        if let Some(ref w) = event.tags.workflow {
            stream_keys.push(format!("workflow:{w}"));
        }
        if let Some(ref s) = event.tags.session {
            stream_keys.push(format!("session:{s}"));
        }

        let mut triggered_anomalies = Vec::new();
        let mut sev_map = self
            .last_anomaly_by_stream
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for sk in stream_keys {
            if let Some(alert) = self.anomaly_detector.observe(&sk, spend, ts) {
                sev_map.insert(sk, alert.severity);
                triggered_anomalies.push(alert);
            } else {
                sev_map.insert(sk, AnomalySeverity::Normal);
            }
        }
        drop(sev_map);

        Some(PostSpanGovernanceOutcome {
            cost_event: event,
            quota_verdict,
            triggered_anomalies,
        })
    }

    pub fn forecast_spend(
        &self,
        horizon_hours: usize,
        remaining_budget_nano_usd: Option<u64>,
    ) -> anyhow::Result<Option<SpendForecastReport>> {
        let Some(ref st) = self.store else {
            return Ok(None);
        };
        let series = st.hourly_spend_series(0, u64::MAX / 3_600_000_000_000)?;
        Ok(Some(self.forecaster.forecast(
            &series,
            horizon_hours,
            remaining_budget_nano_usd,
        )))
    }

    pub fn executive_report(&self, title: impl Into<String>) -> FinOpsExecutiveReport {
        let forecast = self.forecast_spend(24, None).ok().flatten();
        FinOpsReportGenerator::new(10).generate(
            title,
            now_unix_ns(),
            &self.ledger,
            Some(&self.budgets),
            Some(&self.cache_analyzer),
            forecast,
        )
    }

    fn max_active_anomaly_for(&self, tags: &AttributionTags) -> AnomalySeverity {
        let guard = self
            .last_anomaly_by_stream
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut worst = guard
            .get("global")
            .copied()
            .unwrap_or(AnomalySeverity::Normal);
        if let Some(ref u) = tags.user
            && let Some(&s) = guard.get(&format!("user:{u}"))
        {
            worst = worst.max(s);
        }
        if let Some(ref w) = tags.workflow
            && let Some(&s) = guard.get(&format!("workflow:{w}"))
        {
            worst = worst.max(s);
        }
        if let Some(ref sess) = tags.session
            && let Some(&s) = guard.get(&format!("session:{sess}"))
        {
            worst = worst.max(s);
        }
        worst
    }
}

/// `SpanProcessor` connecting `TraceCollector` directly to `FinOpsGovernanceEngine`.
#[derive(Debug, Clone)]
pub struct FinOpsGovernanceSpanProcessor {
    engine: Arc<FinOpsGovernanceEngine>,
}

impl FinOpsGovernanceSpanProcessor {
    pub fn new(engine: Arc<FinOpsGovernanceEngine>) -> Self {
        Self { engine }
    }
}

impl SpanProcessor for FinOpsGovernanceSpanProcessor {
    fn on_end(&self, span: &SpanData) {
        let _ = self.engine.record_completed_span(span, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::budget_quota::{BudgetPeriod, BudgetScope};
    use crate::observability::collector::TraceCollector;
    use crate::observability::semconv::{
        ChatSpanAttributes, GEN_AI_USER_ID, GenAiSystem, GenAiTokenUsage,
    };

    #[test]
    fn end_to_end_finops_governance_downgrades_and_enforces_quotas() {
        let engine = Arc::new(FinOpsGovernanceEngine::in_memory());
        // $0.20 daily quota for user eve with 80% downgrade threshold ($0.16)
        engine.add_budget_rule(
            BudgetQuotaRule::from_usd(
                "eve-daily",
                BudgetScope::User("eve".to_owned()),
                BudgetPeriod::Daily,
                0.20,
            )
            .with_thresholds(0.70, 0.80),
        );

        let collector = TraceCollector::default();
        let tags = AttributionTags {
            user: Some("eve".to_owned()),
            ..Default::default()
        };

        // First call: spend $0.18 on claude-opus-4-1 (2k in * $15/M = $0.03 + 2k out * $75/M = $0.15 -> $0.18 = 90%!)
        let plan1 = engine
            .authorize_request(
                "claude-opus-4-1",
                tags.clone(),
                &ModelRequestConstraints {
                    estimated_prompt_tokens: 2_000,
                    ..Default::default()
                },
                2_000,
                10_000,
            )
            .expect("first request authorized");
        assert_eq!(plan1.routing.selected_model, "claude-opus-4-1");

        let mut chat1 = ChatSpanAttributes::new(GenAiSystem::Anthropic, &plan1.routing.selected_model);
        chat1.usage = Some(GenAiTokenUsage::new(2_000, 2_000));
        let s1 = collector.start_span_at(
            "gen_ai.chat claude-opus-4-1",
            crate::observability::span::SpanKind::Client,
            None,
            chat1.to_attribute_map(),
            Vec::new(),
            10_000,
        );
        s1.set_attribute(GEN_AI_USER_ID, "eve");
        let finished1 = s1.end_at(20_000).unwrap();
        engine.record_completed_span(&finished1, Some(plan1.lease.lease_id));

        // Second call: at 90% budget utilization, requesting claude-opus-4-1 automatically downgrades to claude-sonnet-4!
        let plan2 = engine
            .authorize_request(
                "claude-opus-4-1",
                tags,
                &ModelRequestConstraints {
                    estimated_prompt_tokens: 1_000,
                    ..Default::default()
                },
                500,
                30_000,
            )
            .expect("downgraded request fits within remaining $0.02!");
        assert!(plan2.routing.was_downgraded());
        assert_eq!(plan2.routing.selected_model, "claude-sonnet-4");
    }
}
