//! Exact Nano-USD FinOps Token & Multimodal Cost Calculator and Span Enricher.
//!
//! Computes itemized costs across standard input, output, cached-read, cache-write,
//! reasoning, audio-input, audio-output, and image units with integer nano-USD
//! (`10^-9` USD) precision to eliminate floating-point drift over millions of spans.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::observability::collector::SpanProcessor;
use crate::observability::pricing_registry::{ModelPricingEntry, ModelPricingRegistry, ModelTier};
use crate::observability::semconv::{AttributeValue, GenAiTokenUsage};
use crate::observability::span::SpanData;

pub const NANO_USD_PER_DOLLAR: u64 = 1_000_000_000;
pub const ATTR_FINOPS_COST_TOTAL_USD: &str = "gen_ai.usage.cost_usd";
pub const ATTR_FINOPS_COST_NANO_USD: &str = "gen_ai.usage.cost_nano_usd";
pub const ATTR_FINOPS_CACHE_SAVINGS_USD: &str = "gen_ai.usage.cache_savings_usd";
pub const ATTR_FINOPS_MODEL_TIER: &str = "gen_ai.finops.model_tier";
pub const ATTR_USAGE_AUDIO_INPUT_TOKENS: &str = "gen_ai.usage.audio_input_tokens";
pub const ATTR_USAGE_AUDIO_OUTPUT_TOKENS: &str = "gen_ai.usage.audio_output_tokens";
pub const ATTR_USAGE_IMAGE_COUNT: &str = "gen_ai.usage.image_count";

/// Extended multimodal usage input combining text/cache/reasoning tokens with audio and image units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BillableUsage {
    pub tokens: GenAiTokenUsage,
    pub audio_input_tokens: u64,
    pub audio_output_tokens: u64,
    pub image_count: u64,
}

impl BillableUsage {
    pub const fn from_tokens(tokens: GenAiTokenUsage) -> Self {
        Self {
            tokens,
            audio_input_tokens: 0,
            audio_output_tokens: 0,
            image_count: 0,
        }
    }

    pub const fn with_multimodal(
        mut self,
        audio_input_tokens: u64,
        audio_output_tokens: u64,
        image_count: u64,
    ) -> Self {
        self.audio_input_tokens = audio_input_tokens;
        self.audio_output_tokens = audio_output_tokens;
        self.image_count = image_count;
        self
    }

    pub fn from_span(span: &SpanData) -> Self {
        let summary = span.extract_genai_summary();
        let u64_attr = |key: &str| {
            span.attributes
                .get(key)
                .and_then(AttributeValue::as_i64)
                .and_then(|v| u64::try_from(v).ok())
                .unwrap_or(0)
        };
        Self {
            tokens: summary.usage,
            audio_input_tokens: u64_attr(ATTR_USAGE_AUDIO_INPUT_TOKENS),
            audio_output_tokens: u64_attr(ATTR_USAGE_AUDIO_OUTPUT_TOKENS),
            image_count: u64_attr(ATTR_USAGE_IMAGE_COUNT),
        }
    }
}

/// Itemized cost breakdown in exact nano-USD (`1 USD = 1_000_000_000 nano_usd`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CostBreakdown {
    pub resolved_model: String,
    pub provider: String,
    pub tier: Option<ModelTier>,
    pub long_context_applied: bool,
    pub input_nano_usd: u64,
    pub output_nano_usd: u64,
    pub cache_read_nano_usd: u64,
    pub cache_write_nano_usd: u64,
    pub reasoning_nano_usd: u64,
    pub audio_input_nano_usd: u64,
    pub audio_output_nano_usd: u64,
    pub image_nano_usd: u64,
    pub total_nano_usd: u64,
    /// Net savings from `cache_read_input_tokens` vs uncached input token pricing (can be negative if cache write overhead dominates).
    pub net_cache_savings_nano_usd: i64,
}

impl CostBreakdown {
    pub fn total_usd(&self) -> f64 {
        (self.total_nano_usd as f64) / (NANO_USD_PER_DOLLAR as f64)
    }

    pub fn net_cache_savings_usd(&self) -> f64 {
        (self.net_cache_savings_nano_usd as f64) / (NANO_USD_PER_DOLLAR as f64)
    }

    pub fn accumulate(&mut self, other: &Self) {
        self.input_nano_usd = self.input_nano_usd.saturating_add(other.input_nano_usd);
        self.output_nano_usd = self.output_nano_usd.saturating_add(other.output_nano_usd);
        self.cache_read_nano_usd = self
            .cache_read_nano_usd
            .saturating_add(other.cache_read_nano_usd);
        self.cache_write_nano_usd = self
            .cache_write_nano_usd
            .saturating_add(other.cache_write_nano_usd);
        self.reasoning_nano_usd = self
            .reasoning_nano_usd
            .saturating_add(other.reasoning_nano_usd);
        self.audio_input_nano_usd = self
            .audio_input_nano_usd
            .saturating_add(other.audio_input_nano_usd);
        self.audio_output_nano_usd = self
            .audio_output_nano_usd
            .saturating_add(other.audio_output_nano_usd);
        self.image_nano_usd = self.image_nano_usd.saturating_add(other.image_nano_usd);
        self.total_nano_usd = self.total_nano_usd.saturating_add(other.total_nano_usd);
        self.net_cache_savings_nano_usd = self
            .net_cache_savings_nano_usd
            .saturating_add(other.net_cache_savings_nano_usd);
    }
}

/// Convert `(token_count, usd_per_1m_tokens)` into integer nano-USD with half-up rounding.
/// Since `1 USD = 10^9 nano-USD` and rates are per `10^6` tokens,
/// `1 USD / MTok = 1000 nano-USD / token`.
fn tokens_to_nano_usd(token_count: u64, usd_per_mtok: f64) -> u64 {
    if token_count == 0 || usd_per_mtok <= 0.0 || !usd_per_mtok.is_finite() {
        return 0;
    }
    let nano_per_token = usd_per_mtok * 1_000.0;
    ((token_count as f64) * nano_per_token).round() as u64
}

fn units_to_nano_usd(units: u64, usd_per_unit: f64) -> u64 {
    if units == 0 || usd_per_unit <= 0.0 || !usd_per_unit.is_finite() {
        return 0;
    }
    ((units as f64) * usd_per_unit * (NANO_USD_PER_DOLLAR as f64)).round() as u64
}

/// Stateless/registry-backed FinOps cost calculator.
#[derive(Debug, Clone)]
pub struct FinOpsCostCalculator {
    registry: Arc<ModelPricingRegistry>,
    fallback_entry: Option<ModelPricingEntry>,
}

impl Default for FinOpsCostCalculator {
    fn default() -> Self {
        Self::new(Arc::new(ModelPricingRegistry::with_builtin_catalog()))
    }
}

impl FinOpsCostCalculator {
    pub fn new(registry: Arc<ModelPricingRegistry>) -> Self {
        Self {
            registry,
            fallback_entry: None,
        }
    }

    pub fn with_fallback_pricing(mut self, fallback: ModelPricingEntry) -> Self {
        self.fallback_entry = Some(fallback);
        self
    }

    pub fn registry(&self) -> &Arc<ModelPricingRegistry> {
        &self.registry
    }

    /// Compute itemized `CostBreakdown` for a model and `BillableUsage`.
    pub fn calculate(&self, model: &str, usage: &BillableUsage) -> Option<CostBreakdown> {
        let pricing = self
            .registry
            .resolve(model)
            .or_else(|| self.fallback_entry.clone())?;
        Some(Self::calculate_with_entry(&pricing, usage))
    }

    pub fn calculate_with_entry(pricing: &ModelPricingEntry, usage: &BillableUsage) -> CostBreakdown {
        let total_prompt_context = usage
            .tokens
            .input_tokens
            .saturating_add(usage.tokens.cache_read_input_tokens)
            .saturating_add(usage.tokens.cache_creation_input_tokens);

        let (in_rate, out_rate, cr_rate, cw_rate, lc_applied) = match pricing.long_context {
            Some(lc) if total_prompt_context > lc.threshold_input_tokens => (
                lc.input_usd_per_mtok,
                lc.output_usd_per_mtok,
                lc.cache_read_usd_per_mtok,
                lc.cache_write_usd_per_mtok,
                true,
            ),
            _ => (
                pricing.input_usd_per_mtok,
                pricing.output_usd_per_mtok,
                pricing.cache_read_usd_per_mtok,
                pricing.cache_write_usd_per_mtok,
                false,
            ),
        };

        let input_nano_usd = tokens_to_nano_usd(usage.tokens.input_tokens, in_rate);
        let output_nano_usd = tokens_to_nano_usd(usage.tokens.output_tokens, out_rate);
        let cache_read_nano_usd =
            tokens_to_nano_usd(usage.tokens.cache_read_input_tokens, cr_rate);
        let cache_write_nano_usd =
            tokens_to_nano_usd(usage.tokens.cache_creation_input_tokens, cw_rate);
        let reasoning_nano_usd =
            tokens_to_nano_usd(usage.tokens.reasoning_tokens, pricing.reasoning_usd_per_mtok);
        let audio_input_nano_usd =
            tokens_to_nano_usd(usage.audio_input_tokens, pricing.audio_input_usd_per_mtok);
        let audio_output_nano_usd =
            tokens_to_nano_usd(usage.audio_output_tokens, pricing.audio_output_usd_per_mtok);
        let image_nano_usd = units_to_nano_usd(usage.image_count, pricing.image_usd_per_unit);

        let total_nano_usd = input_nano_usd
            .saturating_add(output_nano_usd)
            .saturating_add(cache_read_nano_usd)
            .saturating_add(cache_write_nano_usd)
            .saturating_add(reasoning_nano_usd)
            .saturating_add(audio_input_nano_usd)
            .saturating_add(audio_output_nano_usd)
            .saturating_add(image_nano_usd);

        // Counterfactual cost had cache_read + cache_creation tokens been billed at standard input rate
        let counterfactual_cache_input = tokens_to_nano_usd(
            usage
                .tokens
                .cache_read_input_tokens
                .saturating_add(usage.tokens.cache_creation_input_tokens),
            in_rate,
        );
        let actual_cache_cost = cache_read_nano_usd.saturating_add(cache_write_nano_usd);
        let net_cache_savings_nano_usd =
            (counterfactual_cache_input as i64) - (actual_cache_cost as i64);

        CostBreakdown {
            resolved_model: pricing.model_id.clone(),
            provider: pricing.provider.clone(),
            tier: Some(pricing.tier),
            long_context_applied: lc_applied,
            input_nano_usd,
            output_nano_usd,
            cache_read_nano_usd,
            cache_write_nano_usd,
            reasoning_nano_usd,
            audio_input_nano_usd,
            audio_output_nano_usd,
            image_nano_usd,
            total_nano_usd,
            net_cache_savings_nano_usd,
        }
    }

    /// Calculate cost directly from a `SpanData` record if it carries a recognized model.
    pub fn calculate_for_span(&self, span: &SpanData) -> Option<CostBreakdown> {
        let summary = span.extract_genai_summary();
        let model = summary.model.as_deref()?;
        let usage = BillableUsage::from_span(span);
        self.calculate(model, &usage)
    }

    /// Return an enriched clone of `SpanData` with FinOps cost attributes stamped onto `span.attributes`.
    pub fn enrich_span(&self, span: &SpanData) -> SpanData {
        let mut out = span.clone();
        if let Some(cost) = self.calculate_for_span(span) {
            out.attributes.insert(
                ATTR_FINOPS_COST_TOTAL_USD.to_owned(),
                AttributeValue::from(cost.total_usd()),
            );
            out.attributes.insert(
                ATTR_FINOPS_COST_NANO_USD.to_owned(),
                AttributeValue::from(cost.total_nano_usd),
            );
            out.attributes.insert(
                ATTR_FINOPS_CACHE_SAVINGS_USD.to_owned(),
                AttributeValue::from(cost.net_cache_savings_usd()),
            );
            if let Some(tier) = cost.tier {
                out.attributes.insert(
                    ATTR_FINOPS_MODEL_TIER.to_owned(),
                    AttributeValue::from(tier.as_str()),
                );
            }
        }
        out
    }
}

/// `SpanProcessor` decorator computing FinOps cost attributes before forwarding to a downstream processor.
#[derive(Debug)]
pub struct CostEnrichingSpanProcessor {
    calculator: FinOpsCostCalculator,
    downstream: Arc<dyn SpanProcessor>,
}

impl CostEnrichingSpanProcessor {
    pub fn new(calculator: FinOpsCostCalculator, downstream: Arc<dyn SpanProcessor>) -> Self {
        Self {
            calculator,
            downstream,
        }
    }
}

impl SpanProcessor for CostEnrichingSpanProcessor {
    fn on_end(&self, span: &SpanData) {
        let enriched = self.calculator.enrich_span(span);
        self.downstream.on_end(&enriched);
    }

    fn force_flush(&self) -> anyhow::Result<()> {
        self.downstream.force_flush()
    }

    fn shutdown(&self) -> anyhow::Result<()> {
        self.downstream.shutdown()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finops_calculator_handles_cache_savings_long_context_and_multimodal() {
        let calc = FinOpsCostCalculator::default();
        // claude-sonnet-4: $3/M in, $15/M out, $0.30/M cache_read, $3.75/M cache_write
        let usage = BillableUsage::from_tokens(
            GenAiTokenUsage::new(10_000, 2_000).with_cache(100_000, 10_000),
        );
        let cost = calc.calculate("claude-sonnet-4", &usage).unwrap();
        assert!(!cost.long_context_applied);
        // 10k*3000 + 2k*15000 + 100k*300 + 10k*3750 = 30M + 30M + 30M + 37.5M = 127,500,000 nano-USD ($0.1275)
        assert_eq!(cost.total_nano_usd, 127_500_000);
        assert!(cost.net_cache_savings_nano_usd > 0);

        // Exceed 200k prompt context -> triggers 2x long-context input pricing on claude-sonnet-4
        let huge = BillableUsage::from_tokens(GenAiTokenUsage::new(250_000, 1_000));
        let lc_cost = calc.calculate("claude-sonnet-4", &huge).unwrap();
        assert!(lc_cost.long_context_applied);
    }
}
