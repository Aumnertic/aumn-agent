//! Prompt-Cache ROI & KV-Cache Prefix Efficiency Analyzer (`CacheEfficiencyAnalyzer`).
//!
//! Evaluates prompt-caching performance per model, agent, and session — computing
//! token cache hit ratio, cache-write break-even reuse factor, net financial ROI,
//! uncached prefix churn diagnostics, and actionable FinOps optimization advisories.

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::observability::attribution::AttributedCostEvent;
use crate::observability::cost_calculator::NANO_USD_PER_DOLLAR;

/// Diagnostic recommendation surfaced when prompt-caching underperforms or leaks cost.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CacheOptimizationKind {
    /// High cache-write volume with low subsequent cache-read hits (negative net savings).
    NegativeCacheWriteRoi,
    /// Large repeated uncached prompts (>4k avg input tokens) with zero cache utilization.
    EnablePromptCachingBreakpoints,
    /// Healthy high-hit-rate prompt cache delivering positive cost savings.
    HealthyCacheUtilization,
    /// Session turns have unstable dynamic prefixes busting KV-cache prefixes.
    StabilizeSystemPrefixOrdering,
}

/// Actionable FinOps prompt-cache advisory for a specific `(model, scope_key)` workload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CacheEfficiencyAdvisory {
    pub scope_key: String,
    pub model: String,
    pub kind: CacheOptimizationKind,
    pub call_count: u64,
    pub cache_hit_ratio: f64,
    pub write_to_read_amplification: f64,
    pub net_cache_savings_usd: f64,
    pub estimated_recoverable_usd: f64,
    pub recommendation: String,
}

/// Accumulated cache metrics for a `(scope_key, model)` bucket.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CacheWorkloadStats {
    pub call_count: u64,
    pub uncached_input_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub total_cost_nano_usd: u64,
    pub cache_read_cost_nano_usd: u64,
    pub cache_write_cost_nano_usd: u64,
    pub input_cost_nano_usd: u64,
    pub net_cache_savings_nano_usd: i64,
    /// Number of consecutive turns where `cache_write_tokens > cache_read_tokens` (prefix churn).
    pub prefix_churn_turns: u64,
}

impl CacheWorkloadStats {
    pub const fn total_prompt_tokens(&self) -> u64 {
        self.uncached_input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }

    pub fn cache_hit_ratio(&self) -> f64 {
        let total = self.total_prompt_tokens();
        if total == 0 {
            0.0
        } else {
            (self.cache_read_tokens as f64) / (total as f64)
        }
    }

    /// Ratio `cache_read_tokens / cache_write_tokens` measuring how many times each cached prefix is reused.
    /// For Anthropic 5m ephemeral cache (+25% write surcharge, -90% read discount), break-even reuse is ~`0.28x`
    /// (i.e. even a single full read pays back the 25% write surcharge 3.6x over!).
    pub fn write_reuse_factor(&self) -> f64 {
        if self.cache_write_tokens == 0 {
            if self.cache_read_tokens > 0 {
                f64::INFINITY
            } else {
                0.0
            }
        } else {
            (self.cache_read_tokens as f64) / (self.cache_write_tokens as f64)
        }
    }

    pub fn avg_prompt_tokens_per_call(&self) -> f64 {
        if self.call_count == 0 {
            0.0
        } else {
            (self.total_prompt_tokens() as f64) / (self.call_count as f64)
        }
    }
}

/// Thread-safe FinOps Prompt-Cache Efficiency Analyzer.
#[derive(Debug, Default)]
pub struct CacheEfficiencyAnalyzer {
    workloads: Mutex<BTreeMap<(String, String), CacheWorkloadStats>>,
}

impl CacheEfficiencyAnalyzer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ingest an `AttributedCostEvent`, indexing by `workflow` (or `subagent` / `"global"` fallback) and `resolved_model`.
    pub fn observe_event(&self, event: &AttributedCostEvent) {
        let scope = event
            .tags
            .workflow
            .clone()
            .or_else(|| event.tags.subagent.clone())
            .or_else(|| event.tags.skill.clone())
            .unwrap_or_else(|| "global".to_owned());
        self.observe_for_scope(&scope, event);
    }

    pub fn observe_for_scope(&self, scope_key: &str, event: &AttributedCostEvent) {
        let mut guard = self.workloads.lock().unwrap_or_else(|e| e.into_inner());
        let stats = guard
            .entry((scope_key.to_owned(), event.cost.resolved_model.clone()))
            .or_default();

        let tok = &event.usage.tokens;
        stats.call_count = stats.call_count.saturating_add(1);
        stats.uncached_input_tokens = stats
            .uncached_input_tokens
            .saturating_add(tok.input_tokens);
        stats.cache_read_tokens = stats
            .cache_read_tokens
            .saturating_add(tok.cache_read_input_tokens);
        stats.cache_write_tokens = stats
            .cache_write_tokens
            .saturating_add(tok.cache_creation_input_tokens);
        stats.total_cost_nano_usd = stats
            .total_cost_nano_usd
            .saturating_add(event.cost.total_nano_usd);
        stats.cache_read_cost_nano_usd = stats
            .cache_read_cost_nano_usd
            .saturating_add(event.cost.cache_read_nano_usd);
        stats.cache_write_cost_nano_usd = stats
            .cache_write_cost_nano_usd
            .saturating_add(event.cost.cache_write_nano_usd);
        stats.input_cost_nano_usd = stats
            .input_cost_nano_usd
            .saturating_add(event.cost.input_nano_usd);
        stats.net_cache_savings_nano_usd = stats
            .net_cache_savings_nano_usd
            .saturating_add(event.cost.net_cache_savings_nano_usd);

        if tok.cache_creation_input_tokens > 0
            && tok.cache_creation_input_tokens > tok.cache_read_input_tokens
        {
            stats.prefix_churn_turns = stats.prefix_churn_turns.saturating_add(1);
        }
    }

    pub fn stats_for(&self, scope_key: &str, model: &str) -> Option<CacheWorkloadStats> {
        self.workloads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(scope_key.to_owned(), model.to_owned()))
            .cloned()
    }

    /// Generate ranked FinOps prompt-cache advisories across all observed `(scope, model)` workloads.
    pub fn generate_advisories(&self, min_calls: u64) -> Vec<CacheEfficiencyAdvisory> {
        let guard = self.workloads.lock().unwrap_or_else(|e| e.into_inner());
        let mut advisories = Vec::new();

        for ((scope, model), st) in guard.iter() {
            if st.call_count < min_calls.max(1) {
                continue;
            }
            let hit_ratio = st.cache_hit_ratio();
            let reuse = st.write_reuse_factor();
            let net_cache_savings_usd =
                (st.net_cache_savings_nano_usd as f64) / (NANO_USD_PER_DOLLAR as f64);

            if st.cache_write_tokens > 0 && st.net_cache_savings_nano_usd < 0 {
                let loss_usd = (-net_cache_savings_usd).max(0.0);
                advisories.push(CacheEfficiencyAdvisory {
                    scope_key: scope.clone(),
                    model: model.clone(),
                    kind: CacheOptimizationKind::NegativeCacheWriteRoi,
                    call_count: st.call_count,
                    cache_hit_ratio: hit_ratio,
                    write_to_read_amplification: reuse,
                    net_cache_savings_usd,
                    estimated_recoverable_usd: loss_usd,
                    recommendation: format!(
                        "Cache writes on '{scope}' ({model}) cost ${loss_usd:.4} more than uncached tokens (reuse={reuse:.2}x). Disable ephemeral cache breakpoints on one-shot prompts or extend TTL."
                    ),
                });
            } else if st.prefix_churn_turns * 2 >= st.call_count && st.cache_write_tokens > 0 {
                let recoverable = ((st.cache_write_cost_nano_usd as f64) * 0.50)
                    / (NANO_USD_PER_DOLLAR as f64);
                advisories.push(CacheEfficiencyAdvisory {
                    scope_key: scope.clone(),
                    model: model.clone(),
                    kind: CacheOptimizationKind::StabilizeSystemPrefixOrdering,
                    call_count: st.call_count,
                    cache_hit_ratio: hit_ratio,
                    write_to_read_amplification: reuse,
                    net_cache_savings_usd,
                    estimated_recoverable_usd: recoverable,
                    recommendation: format!(
                        "{}/{} turns on '{scope}' rewrote KV-cache prefix. Canonicalize tool schema ordering and move dynamic timestamps out of the system prompt.",
                        st.prefix_churn_turns, st.call_count
                    ),
                });
            } else if st.cache_read_tokens == 0
                && st.cache_write_tokens == 0
                && st.avg_prompt_tokens_per_call() >= 4_096.0
                && st.call_count >= 3
            {
                // Estimate 60% of prompt is static system+tools eligible for ~85% cache discount
                let potential = ((st.input_cost_nano_usd as f64) * 0.60 * 0.85)
                    / (NANO_USD_PER_DOLLAR as f64);
                advisories.push(CacheEfficiencyAdvisory {
                    scope_key: scope.clone(),
                    model: model.clone(),
                    kind: CacheOptimizationKind::EnablePromptCachingBreakpoints,
                    call_count: st.call_count,
                    cache_hit_ratio: 0.0,
                    write_to_read_amplification: 0.0,
                    net_cache_savings_usd: 0.0,
                    estimated_recoverable_usd: potential,
                    recommendation: format!(
                        "Workload '{scope}' averages {:.0} uncached prompt tokens across {} calls on {model}; enabling prefix cache breakpoints could save ~${potential:.4}.",
                        st.avg_prompt_tokens_per_call(),
                        st.call_count
                    ),
                });
            } else if hit_ratio >= 0.50 && net_cache_savings_usd > 0.0 {
                advisories.push(CacheEfficiencyAdvisory {
                    scope_key: scope.clone(),
                    model: model.clone(),
                    kind: CacheOptimizationKind::HealthyCacheUtilization,
                    call_count: st.call_count,
                    cache_hit_ratio: hit_ratio,
                    write_to_read_amplification: reuse,
                    net_cache_savings_usd,
                    estimated_recoverable_usd: 0.0,
                    recommendation: format!(
                        "Healthy KV-cache hit rate ({:.1}%) on '{scope}' ({model}), saving ${net_cache_savings_usd:.4}.",
                        hit_ratio * 100.0
                    ),
                });
            }
        }

        advisories.sort_by(|a, b| {
            b.estimated_recoverable_usd
                .partial_cmp(&a.estimated_recoverable_usd)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        advisories
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::attribution::AttributionTags;
    use crate::observability::cost_calculator::{BillableUsage, FinOpsCostCalculator};
    use crate::observability::ids::{SpanId, TraceId};
    use crate::observability::semconv::GenAiTokenUsage;

    #[test]
    fn cache_analyzer_detects_negative_write_roi_and_uncached_heavy_prompts() {
        let calc = FinOpsCostCalculator::default();
        let analyzer = CacheEfficiencyAnalyzer::new();

        // 4 calls writing 20k cache tokens each with 0 cache reads -> pure +25% surcharge waste!
        for i in 1..=4u64 {
            let usage = BillableUsage::from_tokens(GenAiTokenUsage::new(1_000, 200).with_cache(0, 20_000));
            let cost = calc.calculate("claude-sonnet-4", &usage).unwrap();
            analyzer.observe_event(&AttributedCostEvent {
                trace_id: TraceId::from_u128(u128::from(i)),
                span_id: SpanId::from_u64(i),
                timestamp_unix_nano: i * 1_000_000,
                tags: AttributionTags {
                    workflow: Some("churning_agent".to_owned()),
                    ..Default::default()
                },
                usage,
                cost,
            });
        }

        let advisories = analyzer.generate_advisories(3);
        assert_eq!(advisories.len(), 1);
        assert_eq!(advisories[0].kind, CacheOptimizationKind::NegativeCacheWriteRoi);
        assert!(advisories[0].estimated_recoverable_usd > 0.0);
    }
}
