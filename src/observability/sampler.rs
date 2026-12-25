//! OpenTelemetry Trace Sampling Engine.
//!
//! Implements `AlwaysOnSampler`, `AlwaysOffSampler`, deterministic OTel-compliant
//! `TraceIdRatioBasedSampler`, `ParentBasedSampler`, `RateLimitingSampler` (token bucket),
//! and `GenAiRuleBasedSampler` prioritizing errors, handoffs, and tool executions while
//! downsampling high-volume embeddings or health probes.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::observability::ids::{SpanContext, TraceId, now_unix_ns};
use crate::observability::semconv::{
    AttributeValue, GEN_AI_OPERATION_NAME, GEN_AI_REQUEST_MODEL, GenAiOperationKind,
};

/// OpenTelemetry `SamplingDecision`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SamplingDecision {
    /// Drop span completely; neither recorded nor exported (`SAMPLED` flag = false).
    Drop,
    /// Record events/metrics in-process, but do not set `SAMPLED` flag for downstream export.
    RecordOnly,
    /// Record span and set `TraceFlags::SAMPLED` for persistence and OTLP export.
    RecordAndSample,
}

impl SamplingDecision {
    pub const fn is_recording(self) -> bool {
        matches!(self, Self::RecordOnly | Self::RecordAndSample)
    }

    pub const fn is_sampled(self) -> bool {
        matches!(self, Self::RecordAndSample)
    }
}

/// Parameters evaluated by a `Sampler` at span creation time.
#[derive(Debug, Clone)]
pub struct SamplingParameters<'a> {
    pub parent_context: Option<&'a SpanContext>,
    pub trace_id: TraceId,
    pub span_name: &'a str,
    pub attributes: &'a BTreeMap<String, AttributeValue>,
}

/// Result returned by a `Sampler`.
#[derive(Debug, Clone, PartialEq)]
pub struct SamplingResult {
    pub decision: SamplingDecision,
    pub extra_attributes: BTreeMap<String, AttributeValue>,
    pub updated_trace_state: Option<String>,
}

impl SamplingResult {
    pub fn new(decision: SamplingDecision) -> Self {
        Self {
            decision,
            extra_attributes: BTreeMap::new(),
            updated_trace_state: None,
        }
    }

    pub fn with_attribute(
        mut self,
        key: impl Into<String>,
        value: impl Into<AttributeValue>,
    ) -> Self {
        self.extra_attributes.insert(key.into(), value.into());
        self
    }
}

/// Core OpenTelemetry `Sampler` trait.
pub trait Sampler: Send + Sync + fmt::Debug {
    fn should_sample(&self, params: &SamplingParameters<'_>) -> SamplingResult;
    fn description(&self) -> &str;
}

/// Samples 100% of traces (`RecordAndSample`).
#[derive(Debug, Clone, Copy, Default)]
pub struct AlwaysOnSampler;

impl Sampler for AlwaysOnSampler {
    fn should_sample(&self, _params: &SamplingParameters<'_>) -> SamplingResult {
        SamplingResult::new(SamplingDecision::RecordAndSample)
    }

    fn description(&self) -> &str {
        "AlwaysOnSampler"
    }
}

/// Drops 100% of traces (`Drop`).
#[derive(Debug, Clone, Copy, Default)]
pub struct AlwaysOffSampler;

impl Sampler for AlwaysOffSampler {
    fn should_sample(&self, _params: &SamplingParameters<'_>) -> SamplingResult {
        SamplingResult::new(SamplingDecision::Drop)
    }

    fn description(&self) -> &str {
        "AlwaysOffSampler"
    }
}

/// Deterministic ratio-based sampler comparing `trace_id.low_u64()` against a 64-bit upper bound
/// so every service in a distributed trace makes the exact same decision for a given `TraceId`.
#[derive(Debug, Clone)]
pub struct TraceIdRatioBasedSampler {
    ratio: f64,
    upper_bound: u64,
    desc: String,
}

impl TraceIdRatioBasedSampler {
    pub fn new(ratio: f64) -> Self {
        let clamped = if ratio.is_nan() {
            0.0
        } else {
            ratio.clamp(0.0, 1.0)
        };
        let upper_bound = if clamped >= 1.0 {
            u64::MAX
        } else if clamped <= 0.0 {
            0
        } else {
            (clamped * (u64::MAX as f64)) as u64
        };
        Self {
            ratio: clamped,
            upper_bound,
            desc: format!("TraceIdRatioBased{{{clamped:.6}}}"),
        }
    }

    pub const fn ratio(&self) -> f64 {
        self.ratio
    }
}

impl Sampler for TraceIdRatioBasedSampler {
    fn should_sample(&self, params: &SamplingParameters<'_>) -> SamplingResult {
        if self.ratio <= 0.0 {
            return SamplingResult::new(SamplingDecision::Drop);
        }
        if self.ratio >= 1.0 || params.trace_id.low_u64() <= self.upper_bound {
            SamplingResult::new(SamplingDecision::RecordAndSample)
                .with_attribute("otel.sampling.ratio", self.ratio)
        } else {
            SamplingResult::new(SamplingDecision::Drop)
        }
    }

    fn description(&self) -> &str {
        &self.desc
    }
}

/// Standard OpenTelemetry `ParentBased` composite sampler delegating based on parent `SpanContext`.
#[derive(Debug)]
pub struct ParentBasedSampler {
    root: Arc<dyn Sampler>,
    remote_parent_sampled: Arc<dyn Sampler>,
    remote_parent_not_sampled: Arc<dyn Sampler>,
    local_parent_sampled: Arc<dyn Sampler>,
    local_parent_not_sampled: Arc<dyn Sampler>,
    desc: String,
}

impl ParentBasedSampler {
    pub fn new(root: Arc<dyn Sampler>) -> Self {
        let desc = format!("ParentBased{{root={}}}", root.description());
        Self {
            root,
            remote_parent_sampled: Arc::new(AlwaysOnSampler),
            remote_parent_not_sampled: Arc::new(AlwaysOffSampler),
            local_parent_sampled: Arc::new(AlwaysOnSampler),
            local_parent_not_sampled: Arc::new(AlwaysOffSampler),
            desc,
        }
    }

    pub fn with_remote_delegates(
        mut self,
        sampled: Arc<dyn Sampler>,
        not_sampled: Arc<dyn Sampler>,
    ) -> Self {
        self.remote_parent_sampled = sampled;
        self.remote_parent_not_sampled = not_sampled;
        self
    }

    pub fn with_local_delegates(
        mut self,
        sampled: Arc<dyn Sampler>,
        not_sampled: Arc<dyn Sampler>,
    ) -> Self {
        self.local_parent_sampled = sampled;
        self.local_parent_not_sampled = not_sampled;
        self
    }
}

impl Sampler for ParentBasedSampler {
    fn should_sample(&self, params: &SamplingParameters<'_>) -> SamplingResult {
        let Some(parent) = params.parent_context.filter(|c| c.is_valid()) else {
            return self.root.should_sample(params);
        };
        let mut res = match (parent.is_remote, parent.is_sampled()) {
            (true, true) => self.remote_parent_sampled.should_sample(params),
            (true, false) => self.remote_parent_not_sampled.should_sample(params),
            (false, true) => self.local_parent_sampled.should_sample(params),
            (false, false) => self.local_parent_not_sampled.should_sample(params),
        };
        if res.updated_trace_state.is_none() && !parent.trace_state_header.is_empty() {
            res.updated_trace_state = Some(parent.trace_state_header.clone());
        }
        res
    }

    fn description(&self) -> &str {
        &self.desc
    }
}

#[derive(Debug)]
struct TokenBucketState {
    tokens: f64,
    last_refill_ns: u64,
}

/// Token-bucket rate-limiting sampler capping exported traces per second during runaway loops.
#[derive(Debug)]
pub struct RateLimitingSampler {
    max_traces_per_sec: f64,
    burst_capacity: f64,
    state: Mutex<TokenBucketState>,
    desc: String,
}

impl RateLimitingSampler {
    pub fn new(max_traces_per_sec: f64, burst_capacity: f64) -> Self {
        Self::new_at(max_traces_per_sec, burst_capacity, now_unix_ns())
    }

    pub fn new_at(max_traces_per_sec: f64, burst_capacity: f64, initial_ns: u64) -> Self {
        let rate = max_traces_per_sec.max(0.0);
        let burst = burst_capacity.max(1.0);
        Self {
            max_traces_per_sec: rate,
            burst_capacity: burst,
            state: Mutex::new(TokenBucketState {
                tokens: burst,
                last_refill_ns: initial_ns,
            }),
            desc: format!("RateLimitingSampler{{rate={rate:.2}/s,burst={burst:.0}}}"),
        }
    }

    pub fn try_acquire_at(&self, now_ns: u64) -> bool {
        if self.max_traces_per_sec <= 0.0 {
            return false;
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let elapsed_sec = (now_ns.saturating_sub(guard.last_refill_ns) as f64) / 1_000_000_000.0;
        if elapsed_sec > 0.0 {
            guard.tokens =
                (guard.tokens + elapsed_sec * self.max_traces_per_sec).min(self.burst_capacity);
            guard.last_refill_ns = now_ns;
        }
        if guard.tokens >= 1.0 {
            guard.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

impl Sampler for RateLimitingSampler {
    fn should_sample(&self, _params: &SamplingParameters<'_>) -> SamplingResult {
        if self.try_acquire_at(now_unix_ns()) {
            SamplingResult::new(SamplingDecision::RecordAndSample)
                .with_attribute("otel.sampling.strategy", "rate_limited")
        } else {
            SamplingResult::new(SamplingDecision::RecordOnly)
                .with_attribute("otel.sampling.rate_limited_drop", true)
        }
    }

    fn description(&self) -> &str {
        &self.desc
    }
}

/// GenAI-aware rule-based sampler tailored for LLM agent workloads:
/// - Always samples `gen_ai.agent.handoff` and priority frontier models.
/// - Applies independent configurable sampling ratios for `chat`, `execute_tool`, and `embeddings`.
/// - Drops configured noise span names (such as internal health checks).
#[derive(Debug)]
pub struct GenAiRuleBasedSampler {
    chat_sampler: TraceIdRatioBasedSampler,
    tool_sampler: TraceIdRatioBasedSampler,
    embeddings_sampler: TraceIdRatioBasedSampler,
    default_sampler: TraceIdRatioBasedSampler,
    always_sample_handoffs: bool,
    priority_models: HashSet<String>,
    dropped_span_names: HashSet<String>,
}

impl GenAiRuleBasedSampler {
    pub fn new(chat_ratio: f64, tool_ratio: f64, embeddings_ratio: f64, default_ratio: f64) -> Self {
        Self {
            chat_sampler: TraceIdRatioBasedSampler::new(chat_ratio),
            tool_sampler: TraceIdRatioBasedSampler::new(tool_ratio),
            embeddings_sampler: TraceIdRatioBasedSampler::new(embeddings_ratio),
            default_sampler: TraceIdRatioBasedSampler::new(default_ratio),
            always_sample_handoffs: true,
            priority_models: HashSet::new(),
            dropped_span_names: HashSet::new(),
        }
    }

    pub fn with_priority_model(mut self, model: impl Into<String>) -> Self {
        self.priority_models.insert(model.into());
        self
    }

    pub fn with_dropped_span_name(mut self, span_name: impl Into<String>) -> Self {
        self.dropped_span_names.insert(span_name.into());
        self
    }
}

impl Default for GenAiRuleBasedSampler {
    fn default() -> Self {
        Self::new(1.0, 1.0, 0.25, 1.0)
    }
}

impl Sampler for GenAiRuleBasedSampler {
    fn should_sample(&self, params: &SamplingParameters<'_>) -> SamplingResult {
        if self.dropped_span_names.contains(params.span_name) {
            return SamplingResult::new(SamplingDecision::Drop);
        }

        if let Some(parent) = params.parent_context
            && parent.is_valid()
            && parent.is_sampled()
        {
            return SamplingResult::new(SamplingDecision::RecordAndSample)
                .with_attribute("otel.sampling.rule", "parent_sampled");
        }

        if let Some(model) = params
            .attributes
            .get(GEN_AI_REQUEST_MODEL)
            .and_then(AttributeValue::as_str)
            && self.priority_models.contains(model)
        {
            return SamplingResult::new(SamplingDecision::RecordAndSample)
                .with_attribute("otel.sampling.rule", "priority_model");
        }

        let op = params
            .attributes
            .get(GEN_AI_OPERATION_NAME)
            .and_then(AttributeValue::as_str)
            .map(GenAiOperationKind::from_otel_str);

        match op {
            Some(GenAiOperationKind::AgentHandoff) if self.always_sample_handoffs => {
                SamplingResult::new(SamplingDecision::RecordAndSample)
                    .with_attribute("otel.sampling.rule", "agent_handoff")
            }
            Some(GenAiOperationKind::Chat | GenAiOperationKind::TextCompletion) => {
                self.chat_sampler.should_sample(params)
            }
            Some(GenAiOperationKind::ExecuteTool) => self.tool_sampler.should_sample(params),
            Some(GenAiOperationKind::Embeddings) => self.embeddings_sampler.should_sample(params),
            _ => self.default_sampler.should_sample(params),
        }
    }

    fn description(&self) -> &str {
        "GenAiRuleBasedSampler"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::ids::{DeterministicIdGenerator, IdGenerator};

    #[test]
    fn genai_rule_sampler_prioritizes_handoffs_and_filters_dropped_spans() {
        let sampler = GenAiRuleBasedSampler::new(0.5, 1.0, 0.0, 0.5)
            .with_priority_model("claude-opus-4-1")
            .with_dropped_span_name("health.ping");
        let id_gen = DeterministicIdGenerator::new(7);

        let empty = BTreeMap::new();
        let drop_res = sampler.should_sample(&SamplingParameters {
            parent_context: None,
            trace_id: id_gen.new_trace_id(),
            span_name: "health.ping",
            attributes: &empty,
        });
        assert_eq!(drop_res.decision, SamplingDecision::Drop);

        let mut handoff_attrs = BTreeMap::new();
        handoff_attrs.insert(
            GEN_AI_OPERATION_NAME.to_owned(),
            AttributeValue::from("agent.handoff"),
        );
        let handoff_res = sampler.should_sample(&SamplingParameters {
            parent_context: None,
            trace_id: id_gen.new_trace_id(),
            span_name: "gen_ai.agent.handoff",
            attributes: &handoff_attrs,
        });
        assert_eq!(handoff_res.decision, SamplingDecision::RecordAndSample);

        let mut emb_attrs = BTreeMap::new();
        emb_attrs.insert(
            GEN_AI_OPERATION_NAME.to_owned(),
            AttributeValue::from("embeddings"),
        );
        let emb_res = sampler.should_sample(&SamplingParameters {
            parent_context: None,
            trace_id: id_gen.new_trace_id(),
            span_name: "gen_ai.embeddings",
            attributes: &emb_attrs,
        });
        assert_eq!(emb_res.decision, SamplingDecision::Drop);
    }

    #[test]
    fn rate_limiting_sampler_enforces_token_bucket_burst_and_refill() {
        let t0 = 1_000_000_000_000u64;
        let limiter = RateLimitingSampler::new_at(2.0, 2.0, t0);
        assert!(limiter.try_acquire_at(t0));
        assert!(limiter.try_acquire_at(t0));
        assert!(!limiter.try_acquire_at(t0));
        // 500ms later at 2/sec -> 1 token refilled
        assert!(limiter.try_acquire_at(t0 + 500_000_000));
    }
}
