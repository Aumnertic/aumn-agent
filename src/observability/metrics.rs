//! OpenTelemetry GenAI Semantic Convention Metrics Engine.
//!
//! Provides thread-safe Counters, UpDownGauges, and ExplicitBucketHistograms with
//! canonical OTel GenAI instruments (`gen_ai.client.token.usage`,
//! `gen_ai.client.operation.duration`, `gen_ai.server.time_to_first_token`,
//! `gen_ai.server.time_per_output_token`, `gen_ai.agent.tool.invocations`,
//! `gen_ai.agent.handoffs`) plus automatic `SpanProcessor` derivation.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::observability::collector::SpanProcessor;
use crate::observability::ids::now_unix_ns;
use crate::observability::semconv::{
    AttributeValue, GEN_AI_OPERATION_NAME, GEN_AI_REQUEST_MODEL, GEN_AI_SERVER_TPOT_MS,
    GEN_AI_SERVER_TTFT_MS, GEN_AI_SYSTEM, GEN_AI_TOKEN_TYPE, GEN_AI_TOOL_IS_ERROR,
};
use crate::observability::span::{InstrumentationScope, ResourceDescriptor, SpanData};

pub const METRIC_CLIENT_TOKEN_USAGE: &str = "gen_ai.client.token.usage";
pub const METRIC_CLIENT_OPERATION_DURATION: &str = "gen_ai.client.operation.duration";
pub const METRIC_SERVER_TTFT: &str = "gen_ai.server.time_to_first_token";
pub const METRIC_SERVER_TPOT: &str = "gen_ai.server.time_per_output_token";
pub const METRIC_TOOL_INVOCATIONS: &str = "gen_ai.agent.tool.invocations";
pub const METRIC_AGENT_HANDOFFS: &str = "gen_ai.agent.handoffs";
pub const METRIC_ACTIVE_SESSIONS: &str = "gen_ai.session.active_count";

/// Recommended OTel GenAI duration histogram bucket boundaries in seconds.
pub const GEN_AI_DURATION_BUCKETS_SEC: &[f64] = &[
    0.01, 0.02, 0.04, 0.08, 0.16, 0.32, 0.64, 1.28, 2.56, 5.12, 10.24, 20.48, 40.96, 81.92,
];

/// Recommended OTel GenAI token usage histogram bucket boundaries.
pub const GEN_AI_TOKEN_BUCKETS: &[f64] = &[
    1.0, 4.0, 16.0, 64.0, 256.0, 1024.0, 4096.0, 16384.0, 65536.0, 262144.0, 1048576.0,
];

/// Canonical sorted label set partitioning a metric time-series.
pub type MetricLabels = BTreeMap<String, String>;

/// Monotonic 64-bit integer counter instrument partitioned by `MetricLabels`.
#[derive(Debug, Default)]
pub struct CounterInstrument {
    pub name: String,
    pub description: String,
    pub unit: String,
    series: Mutex<BTreeMap<MetricLabels, u64>>,
}

impl CounterInstrument {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        unit: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            unit: unit.into(),
            series: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn add(&self, value: u64, labels: MetricLabels) {
        if value == 0 {
            return;
        }
        let mut guard = self.series.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(labels).or_insert(0);
        *entry = entry.saturating_add(value);
    }

    pub fn get(&self, labels: &MetricLabels) -> u64 {
        self.series
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(labels)
            .copied()
            .unwrap_or(0)
    }

    pub fn total(&self) -> u64 {
        self.series
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .copied()
            .fold(0u64, u64::saturating_add)
    }

    pub fn snapshot(&self) -> Vec<(MetricLabels, u64)> {
        self.series
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect()
    }
}

/// Signed 64-bit UpDownCounter / Gauge instrument partitioned by `MetricLabels`.
#[derive(Debug, Default)]
pub struct UpDownGaugeInstrument {
    pub name: String,
    pub description: String,
    pub unit: String,
    series: Mutex<BTreeMap<MetricLabels, i64>>,
}

impl UpDownGaugeInstrument {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        unit: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            unit: unit.into(),
            series: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn add(&self, delta: i64, labels: MetricLabels) {
        let mut guard = self.series.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(labels).or_insert(0);
        *entry = entry.saturating_add(delta);
    }

    pub fn set(&self, value: i64, labels: MetricLabels) {
        let mut guard = self.series.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(labels, value);
    }

    pub fn snapshot(&self) -> Vec<(MetricLabels, i64)> {
        self.series
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect()
    }
}

/// State of a single histogram label-set series (`bounds.len() + 1` bucket counts, including `+Inf`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistogramPoint {
    pub count: u64,
    pub sum: f64,
    pub min: f64,
    pub max: f64,
    pub explicit_bounds: Vec<f64>,
    pub bucket_counts: Vec<u64>,
}

impl HistogramPoint {
    pub fn new(bounds: &[f64]) -> Self {
        Self {
            count: 0,
            sum: 0.0,
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
            explicit_bounds: bounds.to_vec(),
            bucket_counts: vec![0u64; bounds.len() + 1],
        }
    }

    pub fn record(&mut self, value: f64) {
        if !value.is_finite() {
            return;
        }
        self.count = self.count.saturating_add(1);
        self.sum += value;
        if value < self.min {
            self.min = value;
        }
        if value > self.max {
            self.max = value;
        }
        let idx = self
            .explicit_bounds
            .partition_point(|&bound| bound < value);
        self.bucket_counts[idx] = self.bucket_counts[idx].saturating_add(1);
    }

    pub fn mean(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.sum / (self.count as f64)
        }
    }
}

/// Explicit-bucket OTel Histogram instrument partitioned by `MetricLabels`.
#[derive(Debug)]
pub struct HistogramInstrument {
    pub name: String,
    pub description: String,
    pub unit: String,
    bounds: Vec<f64>,
    series: Mutex<BTreeMap<MetricLabels, HistogramPoint>>,
}

impl HistogramInstrument {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        unit: impl Into<String>,
        bounds: &[f64],
    ) -> Self {
        let mut sorted = bounds.to_vec();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        Self {
            name: name.into(),
            description: description.into(),
            unit: unit.into(),
            bounds: sorted,
            series: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn record(&self, value: f64, labels: MetricLabels) {
        if !value.is_finite() {
            return;
        }
        let mut guard = self.series.lock().unwrap_or_else(|e| e.into_inner());
        let point = guard
            .entry(labels)
            .or_insert_with(|| HistogramPoint::new(&self.bounds));
        point.record(value);
    }

    pub fn snapshot(&self) -> Vec<(MetricLabels, HistogramPoint)> {
        self.series
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
}

/// Exportable point-in-time snapshot of all instruments in a `GenAiMetricsRegistry`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricsSnapshot {
    pub resource: ResourceDescriptor,
    pub scope: InstrumentationScope,
    pub start_time_unix_nano: u64,
    pub timestamp_unix_nano: u64,
    pub counters: Vec<CounterSnapshot>,
    pub gauges: Vec<GaugeSnapshot>,
    pub histograms: Vec<HistogramSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CounterSnapshot {
    pub name: String,
    pub description: String,
    pub unit: String,
    pub points: Vec<(MetricLabels, u64)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GaugeSnapshot {
    pub name: String,
    pub description: String,
    pub unit: String,
    pub points: Vec<(MetricLabels, i64)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistogramSnapshot {
    pub name: String,
    pub description: String,
    pub unit: String,
    pub points: Vec<(MetricLabels, HistogramPoint)>,
}

/// Central OpenTelemetry GenAI Metrics Registry.
#[derive(Debug)]
pub struct GenAiMetricsRegistry {
    resource: ResourceDescriptor,
    scope: InstrumentationScope,
    created_at_ns: u64,
    pub token_usage_counter: CounterInstrument,
    pub token_usage_histogram: HistogramInstrument,
    pub operation_duration: HistogramInstrument,
    pub time_to_first_token: HistogramInstrument,
    pub time_per_output_token: HistogramInstrument,
    pub tool_invocations: CounterInstrument,
    pub agent_handoffs: CounterInstrument,
    pub active_sessions: UpDownGaugeInstrument,
}

impl Default for GenAiMetricsRegistry {
    fn default() -> Self {
        Self::new(ResourceDescriptor::default(), InstrumentationScope::default())
    }
}

impl GenAiMetricsRegistry {
    pub fn new(resource: ResourceDescriptor, scope: InstrumentationScope) -> Self {
        Self {
            resource,
            scope,
            created_at_ns: now_unix_ns(),
            token_usage_counter: CounterInstrument::new(
                "gen_ai.client.token.usage.total",
                "Cumulative count of GenAI input, output, cache, and reasoning tokens",
                "{token}",
            ),
            token_usage_histogram: HistogramInstrument::new(
                METRIC_CLIENT_TOKEN_USAGE,
                "Distribution of GenAI token usage per operation",
                "{token}",
                GEN_AI_TOKEN_BUCKETS,
            ),
            operation_duration: HistogramInstrument::new(
                METRIC_CLIENT_OPERATION_DURATION,
                "GenAI operation duration in seconds",
                "s",
                GEN_AI_DURATION_BUCKETS_SEC,
            ),
            time_to_first_token: HistogramInstrument::new(
                METRIC_SERVER_TTFT,
                "Time to first streaming token in seconds",
                "s",
                GEN_AI_DURATION_BUCKETS_SEC,
            ),
            time_per_output_token: HistogramInstrument::new(
                METRIC_SERVER_TPOT,
                "Time per output token in seconds",
                "s",
                &[0.002, 0.005, 0.01, 0.02, 0.04, 0.08, 0.16, 0.32, 0.64],
            ),
            tool_invocations: CounterInstrument::new(
                METRIC_TOOL_INVOCATIONS,
                "Number of agent tool executions partitioned by tool name and status",
                "{invocation}",
            ),
            agent_handoffs: CounterInstrument::new(
                METRIC_AGENT_HANDOFFS,
                "Number of agent-to-agent handoffs",
                "{handoff}",
            ),
            active_sessions: UpDownGaugeInstrument::new(
                METRIC_ACTIVE_SESSIONS,
                "Currently active agent sessions",
                "{session}",
            ),
        }
    }

    /// Derive and record OTel GenAI metrics automatically from a completed `SpanData`.
    pub fn record_from_span(&self, span: &SpanData) {
        let summary = span.extract_genai_summary();
        let Some(ref operation) = summary.operation else {
            return;
        };

        let mut base_labels = MetricLabels::new();
        base_labels.insert(GEN_AI_OPERATION_NAME.to_owned(), operation.clone());
        if let Some(ref sys) = summary.system {
            base_labels.insert(GEN_AI_SYSTEM.to_owned(), sys.clone());
        }
        if let Some(ref model) = summary.model {
            base_labels.insert(GEN_AI_REQUEST_MODEL.to_owned(), model.clone());
        }
        if span.status.is_error() {
            base_labels.insert("status".to_owned(), "error".to_owned());
        } else {
            base_labels.insert("status".to_owned(), "ok".to_owned());
        }

        self.operation_duration
            .record(span.duration_secs(), base_labels.clone());

        let record_tok = |token_type: &str, count: u64| {
            if count == 0 {
                return;
            }
            let mut lbl = base_labels.clone();
            lbl.insert(GEN_AI_TOKEN_TYPE.to_owned(), token_type.to_owned());
            self.token_usage_counter.add(count, lbl.clone());
            self.token_usage_histogram.record(count as f64, lbl);
        };
        record_tok("input", summary.usage.input_tokens);
        record_tok("output", summary.usage.output_tokens);
        record_tok("cache_read", summary.usage.cache_read_input_tokens);
        record_tok("cache_creation", summary.usage.cache_creation_input_tokens);
        record_tok("reasoning", summary.usage.reasoning_tokens);

        if let Some(ttft_ms) = span
            .attributes
            .get(GEN_AI_SERVER_TTFT_MS)
            .and_then(AttributeValue::as_f64)
        {
            self.time_to_first_token
                .record(ttft_ms / 1000.0, base_labels.clone());
        }
        if let Some(tpot_ms) = span
            .attributes
            .get(GEN_AI_SERVER_TPOT_MS)
            .and_then(AttributeValue::as_f64)
        {
            self.time_per_output_token
                .record(tpot_ms / 1000.0, base_labels.clone());
        }

        if let Some(ref tool_name) = summary.tool_name {
            let is_err = span.status.is_error()
                || span
                    .attributes
                    .get(GEN_AI_TOOL_IS_ERROR)
                    .and_then(AttributeValue::as_bool)
                    .unwrap_or(false);
            let mut tool_lbl = MetricLabels::new();
            tool_lbl.insert("tool_name".to_owned(), tool_name.clone());
            tool_lbl.insert(
                "status".to_owned(),
                if is_err { "error" } else { "ok" }.to_owned(),
            );
            self.tool_invocations.add(1, tool_lbl);
        }

        if let (Some(from), Some(to)) = (summary.handoff_from, summary.handoff_to) {
            let mut handoff_lbl = MetricLabels::new();
            handoff_lbl.insert("from_agent".to_owned(), from);
            handoff_lbl.insert("to_agent".to_owned(), to);
            self.agent_handoffs.add(1, handoff_lbl);
        }
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        let export_counter = |c: &CounterInstrument| CounterSnapshot {
            name: c.name.clone(),
            description: c.description.clone(),
            unit: c.unit.clone(),
            points: c.snapshot(),
        };
        let export_hist = |h: &HistogramInstrument| HistogramSnapshot {
            name: h.name.clone(),
            description: h.description.clone(),
            unit: h.unit.clone(),
            points: h.snapshot(),
        };
        MetricsSnapshot {
            resource: self.resource.clone(),
            scope: self.scope.clone(),
            start_time_unix_nano: self.created_at_ns,
            timestamp_unix_nano: now_unix_ns(),
            counters: vec![
                export_counter(&self.token_usage_counter),
                export_counter(&self.tool_invocations),
                export_counter(&self.agent_handoffs),
            ],
            gauges: vec![GaugeSnapshot {
                name: self.active_sessions.name.clone(),
                description: self.active_sessions.description.clone(),
                unit: self.active_sessions.unit.clone(),
                points: self.active_sessions.snapshot(),
            }],
            histograms: vec![
                export_hist(&self.token_usage_histogram),
                export_hist(&self.operation_duration),
                export_hist(&self.time_to_first_token),
                export_hist(&self.time_per_output_token),
            ],
        }
    }
}

/// `SpanProcessor` adapter feeding completed spans directly into `GenAiMetricsRegistry`.
#[derive(Debug, Clone)]
pub struct MetricsSpanProcessor {
    registry: Arc<GenAiMetricsRegistry>,
}

impl MetricsSpanProcessor {
    pub fn new(registry: Arc<GenAiMetricsRegistry>) -> Self {
        Self { registry }
    }
}

impl SpanProcessor for MetricsSpanProcessor {
    fn on_end(&self, span: &SpanData) {
        self.registry.record_from_span(span);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::collector::TraceCollector;
    use crate::observability::semconv::{
        ChatSpanAttributes, GenAiSystem, GenAiTokenUsage, ToolExecutionAttributes,
    };

    #[test]
    fn metrics_registry_derives_token_duration_and_tool_metrics_from_spans() {
        let registry = Arc::new(GenAiMetricsRegistry::default());
        let collector = TraceCollector::default();
        collector.add_processor(Arc::new(MetricsSpanProcessor::new(Arc::clone(&registry))));

        let mut chat_attrs = ChatSpanAttributes::new(GenAiSystem::OpenAi, "gpt-4.1");
        chat_attrs.ttft_ms = Some(180.0);
        chat_attrs.usage = Some(GenAiTokenUsage::new(800, 250).with_reasoning(150));
        let chat = collector.start_chat_span(None, &chat_attrs);
        chat.end();

        let tool = collector.start_tool_span(
            Some(chat.span_context()),
            &ToolExecutionAttributes::new("sql_query"),
        );
        tool.end();

        assert_eq!(registry.token_usage_counter.total(), 1200);
        assert_eq!(registry.tool_invocations.total(), 1);
        let snap = registry.snapshot();
        assert_eq!(snap.histograms.len(), 4);
    }
}
