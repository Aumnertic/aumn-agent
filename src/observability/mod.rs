//! OpenTelemetry GenAI Observability, FinOps Cost Governance & Flight Recorder.
//!
//! Provides 100% safe, W3C Trace Context Level 2 and OpenTelemetry GenAI v1.30+
//! compliant distributed tracing, semantic metrics, sampling, and context propagation.

#![forbid(unsafe_code)]

pub mod attribution;
pub mod baggage;
pub mod budget_quota;
pub mod burn_anomaly;
pub mod cache_efficiency;
pub mod chrome_trace;
pub mod collector;
pub mod commitment_ledger;
pub mod cost_calculator;
pub mod cost_forecast;
pub mod failure_classifier;
pub mod finops_policy_config;
pub mod finops_report;
pub mod finops_store;
pub mod flight_recorder;
pub mod flight_replayer;
pub mod flight_store;
pub mod governance_engine;
pub mod hdr_histogram;
pub mod ids;
pub mod metrics;
pub mod model_downgrade;
pub mod otlp_exporter;
pub mod otlp_logs;
pub mod pricing_registry;
pub mod prometheus;
pub mod query_engine;
pub mod query_lexer;
pub mod query_parser;
pub mod sampler;
pub mod semconv;
pub mod slo_alerting;
pub mod span;
pub mod span_store;
pub mod speedscope;
pub mod spool_dlq;
pub mod time_travel;
pub mod timeseries_agg;
pub mod token_governor;
pub mod trajectory_diff;
pub mod vcr_cassette;
pub mod w3c_context;
pub mod webhook_dispatcher;

use std::sync::Arc;

pub use attribution::{
    AttributedCostEvent, AttributionDimension, AttributionLedger, AttributionSpanProcessor,
    AttributionTags, SpendAggregate,
};
pub use baggage::{BaggageError, BaggageItem, HEADER_BAGGAGE, W3cBaggage};
pub use budget_quota::{
    BudgetPeriod, BudgetQuotaRule, BudgetScope, HierarchicalBudgetManager,
    HierarchicalQuotaVerdict, QuotaAction, RuleEvaluationStatus,
};
pub use burn_anomaly::{
    AnomalySeverity, BurnAnomalyAlert, BurnDetectorConfig, BurnRateAnomalyDetector,
    StreamBaselineSnapshot,
};
pub use cache_efficiency::{
    CacheEfficiencyAdvisory, CacheEfficiencyAnalyzer, CacheOptimizationKind, CacheWorkloadStats,
};
pub use chrome_trace::{ChromeTraceDocument, ChromeTraceEvent, ChromeTraceExporter};
pub use collector::{
    AssembledSpanNode, AssembledTrace, CollectorConfig, InMemorySpanProcessor,
    RedactingSpanProcessor, SpanProcessor, TraceCollector, assemble_trace_tree,
};
pub use commitment_ledger::{
    AmortizedSpendAllocation, CommitmentDiscountLedger, CommitmentKpiSummary, MultiCurrencyFxBook,
    PrepaidCreditLot,
};
pub use cost_calculator::{
    BillableUsage, CostBreakdown, CostEnrichingSpanProcessor, FinOpsCostCalculator,
    NANO_USD_PER_DOLLAR,
};
pub use cost_forecast::{FinOpsCostForecaster, ForecastConfig, SpendForecastReport};
pub use failure_classifier::{
    ClassifierConfig, FailureDiagnosis, FailureRootCauseCategory, FailureRootCauseClassifier,
};
pub use finops_policy_config::{
    DeclarativeQuotaSpec, FinOpsConfigError, FinOpsPolicyManifest, FinOpsPolicySimulator,
    PolicyDryRunReport,
};
pub use finops_report::{ChargebackLineItem, FinOpsExecutiveReport, FinOpsReportGenerator};
pub use finops_store::{FinOpsStoreSpanProcessor, HourlySpendPoint, SqliteFinOpsStore};
pub use flight_recorder::{
    AgentFlightRecorder, FlightRecorderSpanProcessor, StreamingLlmRecorder,
};
pub use flight_replayer::{
    CassetteReplayer, FuzzyDriftNotice, ReplayDivergenceError, ReplayMatchMode, StreamReplayPacing,
};
pub use flight_store::{CassetteMetadataRow, SqliteFlightStore};
pub use governance_engine::{
    FinOpsGovernanceEngine, FinOpsGovernanceSpanProcessor, PostSpanGovernanceOutcome,
    PreFlightGovernancePlan,
};
pub use hdr_histogram::{HdrLatencyHistogram, LatencyPercentileSummary};
pub use ids::{
    DeterministicIdGenerator, IdGenerator, IdParseError, RandomIdGenerator, SpanContext, SpanId,
    TimestampedIdGenerator, TraceFlags, TraceId, now_unix_ms, now_unix_ns,
};
pub use metrics::{
    CounterInstrument, GenAiMetricsRegistry, HistogramInstrument, HistogramPoint, MetricLabels,
    MetricsSnapshot, MetricsSpanProcessor, UpDownGaugeInstrument,
};
pub use model_downgrade::{
    DowngradePolicyConfig, DowngradeReason, ModelDowngradePolicyEngine, ModelRequestConstraints,
    ModelRoutingDecision,
};
pub use otlp_exporter::{
    BatchOtlpExporter, OtlpExporterConfig, OtlpExporterStats, OtlpExporterStatsSnapshot,
    OtlpHttpClient, encode_otlp_metrics_json, encode_otlp_traces_json,
};
pub use otlp_logs::{LogSeverity, OtelLogRecord, OtlpLogExporter, encode_otlp_logs_json};
pub use pricing_registry::{
    LongContextTier, ModelPricingEntry, ModelPricingRegistry, ModelTier,
};
pub use prometheus::{
    CONTENT_TYPE_OPENMETRICS_100, CONTENT_TYPE_PROMETHEUS_004, ExpositionDialect,
    PrometheusExpositionFormatter,
};
pub use query_engine::{
    QueryExecutionResult, QueryResultRow, TelemetryQueryEngine, evaluate_predicate,
};
pub use query_lexer::{QueryLexError, QueryLexer, QueryToken, QueryTokenKind};
pub use query_parser::{
    AggFunc, AggregationSpec, CompareOp, CompiledSqlFilter, OrderBySpec, PredicateExpr,
    QueryLiteral, QueryParseError, TelemetryQuery, compile_sqlite_pushdown,
};
pub use sampler::{
    AlwaysOffSampler, AlwaysOnSampler, GenAiRuleBasedSampler, ParentBasedSampler,
    RateLimitingSampler, Sampler, SamplingDecision, SamplingParameters, SamplingResult,
    TraceIdRatioBasedSampler,
};
pub use semconv::{
    AgentHandoffAttributes, AttributeLimits, AttributeValue, ChatSpanAttributes,
    ContentCapturePolicy, EmbeddingsAttributes, GenAiOperationKind, GenAiSystem, GenAiTokenUsage,
    ToolExecutionAttributes, truncate_utf8_chars,
};
pub use slo_alerting::{
    MultiWindowBurnRule, SliDefinition, SloAlertSeverity, SloAlertState, SloBurnAlertEngine,
    SloBurnAlertEvent, SloSpanProcessor, SloSpec, SloStatusSnapshot,
};
pub use span::{
    ActiveSpan, GenAiSpanSummary, InstrumentationScope, ResourceDescriptor, SpanData, SpanEvent,
    SpanKind, SpanLink, SpanStatus,
};
pub use span_store::{
    ModelUsageAggregate, SqliteSpanProcessor, SqliteSpanStore, StoredTraceSummary, TraceListFilter,
};
pub use speedscope::{
    FlamegraphWeightKind, SpeedscopeDocument, SpeedscopeExporter, SpeedscopeFrame,
    SpeedscopeProfile,
};
pub use spool_dlq::{DlqBatchEntry, DlqSignalKind, DlqSpoolConfig, DlqSpoolStats, OtlpDlqSpool};
pub use time_travel::{
    DebugBreakpoint, StateFieldMutation, TimeTravelDebugger, TimeTravelFrame, diff_json_values,
};
pub use timeseries_agg::{
    RollupResolution, TelemetryTimeSeriesAggregator, TimeSeriesBucketPoint,
    TimeSeriesSpanProcessor,
};
pub use token_governor::{
    AdmissionRejection, BudgetLease, GovernorConfig, TokenAdmissionGovernor,
};
pub use trajectory_diff::{
    AlignedStepDiff, StepAlignmentKind, TrajectoryDiffAnalyzer, TrajectoryDiffReport,
    TrajectoryStep, trigram_similarity,
};
pub use vcr_cassette::{
    CassetteEntry, CassettePayload, RecordedChatMessage, RecordedLlmInteraction,
    RecordedStateCheckpoint, RecordedStreamChunk, RecordedToolSideEffect, VcrCassette,
    canonicalize_json_value,
};
pub use w3c_context::{
    HEADER_TRACEPARENT, HEADER_TRACESTATE, HeaderCarrier, PropagatedContext, TraceParent,
    TraceState, W3cContextError, W3cPropagator,
};
pub use webhook_dispatcher::{
    AlertWebhookDispatcher, UnifiedAlertNotification, WebhookDispatchStatsSnapshot,
    WebhookPayloadFormat, WebhookTargetConfig, compute_webhook_hmac_signature,
    verify_webhook_hmac_signature,
};

/// Integrated runtime facade wiring together `TraceCollector`, `GenAiMetricsRegistry`,
/// and `W3cPropagator`.
#[derive(Debug)]
pub struct ObservabilityHub {
    pub collector: Arc<TraceCollector>,
    pub metrics: Arc<GenAiMetricsRegistry>,
    pub propagator: W3cPropagator,
}

impl Default for ObservabilityHub {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl ObservabilityHub {
    /// Construct an in-memory `ObservabilityHub` with default GenAI sampling and metrics derivation.
    pub fn in_memory() -> Self {
        Self::build(
            CollectorConfig::default(),
            Arc::new(GenAiRuleBasedSampler::default()),
        )
    }

    pub fn build(config: CollectorConfig, sampler: Arc<dyn Sampler>) -> Self {
        let metrics = Arc::new(GenAiMetricsRegistry::new(
            config.resource.clone(),
            config.scope.clone(),
        ));
        let collector = Arc::new(TraceCollector::new(
            config,
            Arc::new(TimestampedIdGenerator),
            sampler,
        ));
        collector.add_processor(Arc::new(MetricsSpanProcessor::new(Arc::clone(&metrics))));
        Self {
            collector,
            metrics,
            propagator: W3cPropagator::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observability_hub_integrates_collector_metrics_and_propagator() {
        let hub = ObservabilityHub::in_memory();
        let mut attrs = ChatSpanAttributes::new(GenAiSystem::GoogleGemini, "gemini-2.5-pro");
        attrs.usage = Some(GenAiTokenUsage::new(900, 300));
        let span = hub.collector.start_chat_span(None, &attrs);

        let mut outbound_headers = std::collections::HashMap::new();
        hub.propagator
            .inject(span.span_context(), None, &mut outbound_headers);
        assert!(outbound_headers.contains_key("traceparent"));

        let tid = span.trace_id();
        span.end();

        assert_eq!(hub.metrics.token_usage_counter.total(), 1200);
        assert_eq!(hub.collector.assemble_recent_trace(tid).total_spans, 1);
    }
}
