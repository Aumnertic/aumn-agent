//! Chargeback / Showback Invoice & Executive FinOps Report Synthesizer (`FinOpsReportGenerator`).
//!
//! Compiles itemized organizational chargeback statements across users, channels,
//! skills, workflows, subagents, and models — exporting structured JSON, RFC 4180
//! CSV line items, and Markdown executive digests including prompt-cache ROI and
//! spend forecast advisories.

use serde::{Deserialize, Serialize};

use crate::observability::attribution::{AttributionDimension, AttributionLedger, SpendAggregate};
use crate::observability::budget_quota::{HierarchicalBudgetManager, QuotaAction};
use crate::observability::cache_efficiency::{CacheEfficiencyAdvisory, CacheEfficiencyAnalyzer};
use crate::observability::cost_calculator::NANO_USD_PER_DOLLAR;
use crate::observability::cost_forecast::SpendForecastReport;

/// Single chargeback line item attributing tokens, calls, cache savings, and cost share.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChargebackLineItem {
    pub dimension: AttributionDimension,
    pub entity_key: String,
    pub call_count: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_nano_usd: u64,
    pub total_usd: f64,
    pub net_cache_savings_usd: f64,
    pub share_of_global_pct: f64,
}

/// Complete FinOps Executive & Chargeback Statement over a reporting period.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FinOpsExecutiveReport {
    pub report_title: String,
    pub generated_at_unix_nano: u64,
    pub global_calls: u64,
    pub global_tokens: u64,
    pub global_cost_nano_usd: u64,
    pub global_cost_usd: f64,
    pub global_net_cache_savings_usd: f64,
    pub by_user: Vec<ChargebackLineItem>,
    pub by_workflow: Vec<ChargebackLineItem>,
    pub by_skill: Vec<ChargebackLineItem>,
    pub by_subagent: Vec<ChargebackLineItem>,
    pub by_model: Vec<ChargebackLineItem>,
    pub at_risk_quotas: Vec<String>,
    pub cache_advisories: Vec<CacheEfficiencyAdvisory>,
    pub forecast: Option<SpendForecastReport>,
}

impl FinOpsExecutiveReport {
    /// Render all chargeback slices into RFC 4180 compliant CSV text.
    pub fn to_csv(&self) -> String {
        let mut out = String::from(
            "dimension,entity_key,call_count,input_tokens,output_tokens,cached_tokens,reasoning_tokens,total_usd,net_cache_savings_usd,share_of_global_pct\n",
        );
        for slice in [
            &self.by_user,
            &self.by_workflow,
            &self.by_skill,
            &self.by_subagent,
            &self.by_model,
        ] {
            for item in slice {
                out.push_str(&format!(
                    "{},{},{},{},{},{},{},{:.6},{:.6},{:.2}\n",
                    item.dimension.as_str(),
                    csv_escape(&item.entity_key),
                    item.call_count,
                    item.input_tokens,
                    item.output_tokens,
                    item.cached_tokens,
                    item.reasoning_tokens,
                    item.total_usd,
                    item.net_cache_savings_usd,
                    item.share_of_global_pct,
                ));
            }
        }
        out
    }

    /// Render a concise Markdown executive FinOps summary digest.
    pub fn to_markdown(&self) -> String {
        let mut md = String::new();
        md.push_str(&format!("# {}\n\n", self.report_title));
        md.push_str("## Global Spend Overview\n\n");
        md.push_str(&format!(
            "- **Total Cost**: `${:.4}` ({} calls, {} total tokens)\n",
            self.global_cost_usd, self.global_calls, self.global_tokens
        ));
        md.push_str(&format!(
            "- **Net Prompt-Cache Savings**: `${:.4}`\n",
            self.global_net_cache_savings_usd
        ));
        if let Some(ref fc) = self.forecast {
            md.push_str(&format!(
                "- **Forecast (+{}h)**: `${:.4}` (95% upper bound `${:.4}`)\n",
                fc.horizon_hours,
                fc.projected_additional_usd(),
                fc.upper_95_additional_usd()
            ));
            if let Some(hrs) = fc.estimated_hours_to_exhaustion {
                md.push_str(&format!(
                    "- **Budget Exhaustion Warning**: ~`{hrs:.1}` hours remaining at current trend\n"
                ));
            }
        }

        append_markdown_slice(&mut md, "Top Spend by Model", &self.by_model);
        append_markdown_slice(&mut md, "Top Spend by User", &self.by_user);
        append_markdown_slice(&mut md, "Top Spend by Workflow", &self.by_workflow);

        if !self.at_risk_quotas.is_empty() {
            md.push_str("\n## At-Risk Budget Quotas\n\n");
            for q in &self.at_risk_quotas {
                md.push_str(&format!("- {q}\n"));
            }
        }

        if !self.cache_advisories.is_empty() {
            md.push_str("\n## Prompt-Cache Optimization Advisories\n\n");
            for adv in &self.cache_advisories {
                md.push_str(&format!(
                    "- **{}** (`{}`): {}\n",
                    adv.scope_key, adv.model, adv.recommendation
                ));
            }
        }
        md
    }
}

fn append_markdown_slice(md: &mut String, heading: &str, items: &[ChargebackLineItem]) {
    if items.is_empty() {
        return;
    }
    md.push_str(&format!("\n## {heading}\n\n"));
    md.push_str("| Entity | Calls | Input Tok | Output Tok | Cached Tok | Cost (USD) | Share |\n");
    md.push_str("|--------|------:|----------:|-----------:|-----------:|-----------:|------:|\n");
    for item in items {
        md.push_str(&format!(
            "| `{}` | {} | {} | {} | {} | ${:.4} | {:.1}% |\n",
            item.entity_key,
            item.call_count,
            item.input_tokens,
            item.output_tokens,
            item.cached_tokens,
            item.total_usd,
            item.share_of_global_pct,
        ));
    }
}

fn csv_escape(raw: &str) -> String {
    if raw.contains(',') || raw.contains('"') || raw.contains('\n') {
        format!("\"{}\"", raw.replace('"', "\"\""))
    } else {
        raw.to_owned()
    }
}

/// Builder generating `FinOpsExecutiveReport` snapshots from live FinOps components.
#[derive(Debug, Default, Clone, Copy)]
pub struct FinOpsReportGenerator {
    pub top_k_per_dimension: usize,
}

impl FinOpsReportGenerator {
    pub const fn new(top_k_per_dimension: usize) -> Self {
        Self {
            top_k_per_dimension,
        }
    }

    pub fn generate(
        &self,
        title: impl Into<String>,
        now_ns: u64,
        ledger: &AttributionLedger,
        budgets: Option<&HierarchicalBudgetManager>,
        cache_analyzer: Option<&CacheEfficiencyAnalyzer>,
        forecast: Option<SpendForecastReport>,
    ) -> FinOpsExecutiveReport {
        let top_k = if self.top_k_per_dimension == 0 {
            10
        } else {
            self.top_k_per_dimension
        };
        let global = ledger.global_spend();
        let global_nano = global.total_nano_usd;

        let build_slice = |dim: AttributionDimension| -> Vec<ChargebackLineItem> {
            ledger
                .top_spenders(dim, top_k)
                .into_iter()
                .map(|(key, agg)| to_line_item(dim, key, &agg, global_nano))
                .collect()
        };

        let mut at_risk_quotas = Vec::new();
        if let Some(mgr) = budgets {
            let global_verdict =
                mgr.evaluate(&Default::default(), 0, now_ns, false);
            for ev in global_verdict.matched_evaluations {
                if ev.action >= QuotaAction::SoftWarn {
                    at_risk_quotas.push(format!(
                        "Rule `{}` ({}) at {:.1}% utilization (${:.4} / ${:.4})",
                        ev.rule_id,
                        ev.scope_label,
                        ev.utilization_ratio * 100.0,
                        (ev.spent_nano_usd as f64) / (NANO_USD_PER_DOLLAR as f64),
                        (ev.limit_nano_usd as f64) / (NANO_USD_PER_DOLLAR as f64),
                    ));
                }
            }
        }

        let cache_advisories = cache_analyzer
            .map(|ca| ca.generate_advisories(2))
            .unwrap_or_default();

        FinOpsExecutiveReport {
            report_title: title.into(),
            generated_at_unix_nano: now_ns,
            global_calls: global.call_count,
            global_tokens: global.tokens.total_tokens(),
            global_cost_nano_usd: global_nano,
            global_cost_usd: (global_nano as f64) / (NANO_USD_PER_DOLLAR as f64),
            global_net_cache_savings_usd: (global.net_cache_savings_nano_usd as f64)
                / (NANO_USD_PER_DOLLAR as f64),
            by_user: build_slice(AttributionDimension::User),
            by_workflow: build_slice(AttributionDimension::Workflow),
            by_skill: build_slice(AttributionDimension::Skill),
            by_subagent: build_slice(AttributionDimension::Subagent),
            by_model: build_slice(AttributionDimension::Model),
            at_risk_quotas,
            cache_advisories,
            forecast,
        }
    }
}

fn to_line_item(
    dimension: AttributionDimension,
    entity_key: String,
    agg: &SpendAggregate,
    global_nano: u64,
) -> ChargebackLineItem {
    let share = if global_nano == 0 {
        0.0
    } else {
        ((agg.total_nano_usd as f64) / (global_nano as f64)) * 100.0
    };
    ChargebackLineItem {
        dimension,
        entity_key,
        call_count: agg.call_count,
        input_tokens: agg.tokens.input_tokens,
        output_tokens: agg.tokens.output_tokens,
        cached_tokens: agg
            .tokens
            .cache_read_input_tokens
            .saturating_add(agg.tokens.cache_creation_input_tokens),
        reasoning_tokens: agg.tokens.reasoning_tokens,
        total_nano_usd: agg.total_nano_usd,
        total_usd: agg.total_usd(),
        net_cache_savings_usd: (agg.net_cache_savings_nano_usd as f64)
            / (NANO_USD_PER_DOLLAR as f64),
        share_of_global_pct: share,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::collector::TraceCollector;
    use crate::observability::semconv::{
        ChatSpanAttributes, GEN_AI_USER_ID, GEN_AI_WORKFLOW_ID, GenAiSystem, GenAiTokenUsage,
    };

    #[test]
    fn finops_report_generator_produces_markdown_and_csv_chargebacks() {
        let ledger = AttributionLedger::default();
        let collector = TraceCollector::default();
        let mut chat = ChatSpanAttributes::new(GenAiSystem::Anthropic, "claude-sonnet-4");
        chat.usage = Some(GenAiTokenUsage::new(8_000, 1_500).with_cache(20_000, 0));
        let span = collector.start_chat_span(None, &chat);
        span.set_attribute(GEN_AI_USER_ID, "dana");
        span.set_attribute(GEN_AI_WORKFLOW_ID, "weekly_okr");
        let finished = span.end().unwrap();
        ledger.record_span(&finished);

        let gen_report = FinOpsReportGenerator::new(5);
        let rep = gen_report.generate("Weekly FinOps Statement", 1_000_000, &ledger, None, None, None);
        assert_eq!(rep.by_user[0].entity_key, "dana");
        assert!((rep.by_user[0].share_of_global_pct - 100.0).abs() < 1e-6);

        let csv = rep.to_csv();
        assert!(csv.contains("user,dana,1,8000,1500,20000"));
        let md = rep.to_markdown();
        assert!(md.contains("Weekly FinOps Statement"));
    }
}
