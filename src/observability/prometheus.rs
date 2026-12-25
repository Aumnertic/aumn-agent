//! Prometheus 0.0.4 & OpenMetrics 1.0.0 Text Exposition Formatter (`PrometheusExpositionFormatter`).
//!
//! Renders `MetricsSnapshot` instruments (counters, gauges, explicit-bucket histograms),
//! FinOps cost/budget utilization metrics from `FinOpsGovernanceEngine`, and HDR tail
//! latency quantile gauges into scrape-ready Prometheus (`text/plain; version=0.0.4`)
//! or OpenMetrics (`application/openmetrics-text; version=1.0.0`) text payloads.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::observability::attribution::AttributionDimension;
use crate::observability::governance_engine::FinOpsGovernanceEngine;
use crate::observability::hdr_histogram::LatencyPercentileSummary;
use crate::observability::metrics::{MetricLabels, MetricsSnapshot};

pub const CONTENT_TYPE_PROMETHEUS_004: &str = "text/plain; version=0.0.4; charset=utf-8";
pub const CONTENT_TYPE_OPENMETRICS_100: &str =
    "application/openmetrics-text; version=1.0.0; charset=utf-8";

/// Wire dialect emitted by `PrometheusExpositionFormatter`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ExpositionDialect {
    #[default]
    Prometheus004,
    OpenMetrics100,
}

impl ExpositionDialect {
    pub const fn content_type(self) -> &'static str {
        match self {
            Self::Prometheus004 => CONTENT_TYPE_PROMETHEUS_004,
            Self::OpenMetrics100 => CONTENT_TYPE_OPENMETRICS_100,
        }
    }
}

/// Sanitize an OpenTelemetry dotted metric name (`gen_ai.client.token.usage`) into a
/// valid Prometheus metric identifier (`[a-zA-Z_:][a-zA-Z0-9_:]*`).
pub fn sanitize_metric_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for (idx, ch) in raw.chars().enumerate() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == ':' {
            if idx == 0 && ch.is_ascii_digit() {
                out.push('_');
            }
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "_unnamed_metric".to_owned()
    } else {
        out
    }
}

/// Sanitize a Prometheus label name (`[a-zA-Z_][a-zA-Z0-9_]*`).
pub fn sanitize_label_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for (idx, ch) in raw.chars().enumerate() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            if idx == 0 && ch.is_ascii_digit() {
                out.push('_');
            }
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "_label".to_owned()
    } else {
        out
    }
}

/// Escape `\` -> `\\`, `"` -> `\"`, and `\n` -> `\n` inside Prometheus label values and HELP strings.
pub fn escape_label_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            other => out.push(other),
        }
    }
    out
}

fn format_prom_float(val: f64) -> String {
    if val.is_nan() {
        "NaN".to_owned()
    } else if val == f64::INFINITY {
        "+Inf".to_owned()
    } else if val == f64::NEG_INFINITY {
        "-Inf".to_owned()
    } else {
        let mut s = format!("{val}");
        if s.is_empty() {
            s.push('0');
        }
        s
    }
}

fn render_labels(
    base_labels: &MetricLabels,
    const_labels: &BTreeMap<String, String>,
    extra: Option<(&str, &str)>,
) -> String {
    let mut merged: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in const_labels {
        merged.insert(sanitize_label_name(k), v.clone());
    }
    for (k, v) in base_labels {
        merged.insert(sanitize_label_name(k), v.clone());
    }
    if let Some((ek, ev)) = extra {
        merged.insert(sanitize_label_name(ek), ev.to_owned());
    }
    if merged.is_empty() {
        return String::new();
    }
    let mut buf = String::from("{");
    for (idx, (k, v)) in merged.iter().enumerate() {
        if idx > 0 {
            buf.push(',');
        }
        buf.push_str(k);
        buf.push_str("=\"");
        buf.push_str(&escape_label_value(v));
        buf.push('"');
    }
    buf.push('}');
    buf
}

/// Prometheus 0.0.4 & OpenMetrics 1.0.0 Text Exposition Renderer.
#[derive(Debug, Clone)]
pub struct PrometheusExpositionFormatter {
    pub dialect: ExpositionDialect,
    pub namespace_prefix: Option<String>,
    pub include_resource_target_info: bool,
    pub const_labels: BTreeMap<String, String>,
}

impl Default for PrometheusExpositionFormatter {
    fn default() -> Self {
        Self {
            dialect: ExpositionDialect::Prometheus004,
            namespace_prefix: None,
            include_resource_target_info: true,
            const_labels: BTreeMap::new(),
        }
    }
}

impl PrometheusExpositionFormatter {
    pub fn openmetrics() -> Self {
        Self {
            dialect: ExpositionDialect::OpenMetrics100,
            ..Self::default()
        }
    }

    pub fn with_namespace(mut self, prefix: impl Into<String>) -> Self {
        self.namespace_prefix = Some(sanitize_metric_name(&prefix.into()));
        self
    }

    pub fn with_const_label(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.const_labels.insert(key.into(), value.into());
        self
    }

    fn qualify_name(&self, raw: &str) -> String {
        let clean = sanitize_metric_name(raw);
        match &self.namespace_prefix {
            Some(ns) if !ns.is_empty() => format!("{ns}_{clean}"),
            _ => clean,
        }
    }

    /// Render a `MetricsSnapshot` (plus optional FinOps governance & HDR latency series) into exposition text.
    pub fn format_all(
        &self,
        snapshot: &MetricsSnapshot,
        finops: Option<&FinOpsGovernanceEngine>,
        hdr_series: &[(&str, LatencyPercentileSummary)],
        now_ns: u64,
    ) -> String {
        let mut out = String::with_capacity(4096);

        if self.include_resource_target_info {
            let mut target_labels = MetricLabels::new();
            for (k, v) in snapshot.resource.to_attribute_map() {
                if let Some(s) = v.as_str() {
                    target_labels.insert(k, s.to_owned());
                }
            }
            out.push_str("# TYPE target_info gauge\n");
            out.push_str("# HELP target_info Target metadata for the OpenTelemetry resource\n");
            let lbl = render_labels(&target_labels, &self.const_labels, None);
            out.push_str(&format!("target_info{lbl} 1\n"));
        }

        // 1. Counters
        for counter in &snapshot.counters {
            if counter.points.is_empty() {
                continue;
            }
            let base = self
                .qualify_name(&counter.name)
                .trim_end_matches("_total")
                .to_owned();
            let sample_name = format!("{base}_total");
            let family_name = match self.dialect {
                ExpositionDialect::OpenMetrics100 => base.as_str(),
                ExpositionDialect::Prometheus004 => sample_name.as_str(),
            };
            out.push_str(&format!(
                "# HELP {family_name} {}\n",
                escape_label_value(&counter.description)
            ));
            out.push_str(&format!("# TYPE {family_name} counter\n"));
            for (labels, val) in &counter.points {
                let lbl = render_labels(labels, &self.const_labels, None);
                out.push_str(&format!("{sample_name}{lbl} {val}\n"));
            }
        }

        // 2. Gauges
        for gauge in &snapshot.gauges {
            if gauge.points.is_empty() {
                continue;
            }
            let name = self.qualify_name(&gauge.name);
            out.push_str(&format!(
                "# HELP {name} {}\n",
                escape_label_value(&gauge.description)
            ));
            out.push_str(&format!("# TYPE {name} gauge\n"));
            for (labels, val) in &gauge.points {
                let lbl = render_labels(labels, &self.const_labels, None);
                out.push_str(&format!("{name}{lbl} {val}\n"));
            }
        }

        // 3. Explicit-Bucket Histograms (Prometheus requires cumulative `le` bucket counts!)
        for hist in &snapshot.histograms {
            if hist.points.is_empty() {
                continue;
            }
            let mut name = self.qualify_name(&hist.name);
            if hist.unit == "s" && !name.ends_with("_seconds") {
                name.push_str("_seconds");
            }
            out.push_str(&format!(
                "# HELP {name} {}\n",
                escape_label_value(&hist.description)
            ));
            if self.dialect == ExpositionDialect::OpenMetrics100 && hist.unit == "s" {
                out.push_str(&format!("# UNIT {name} seconds\n"));
            }
            out.push_str(&format!("# TYPE {name} histogram\n"));

            for (labels, pt) in &hist.points {
                let mut cumulative = 0u64;
                for (b_idx, &bound) in pt.explicit_bounds.iter().enumerate() {
                    cumulative = cumulative.saturating_add(pt.bucket_counts[b_idx]);
                    let le_str = format_prom_float(bound);
                    let lbl = render_labels(labels, &self.const_labels, Some(("le", &le_str)));
                    out.push_str(&format!("{name}_bucket{lbl} {cumulative}\n"));
                }
                let inf_count = pt
                    .bucket_counts
                    .last()
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(cumulative);
                let inf_lbl = render_labels(labels, &self.const_labels, Some(("le", "+Inf")));
                out.push_str(&format!("{name}_bucket{inf_lbl} {inf_count}\n"));

                let base_lbl = render_labels(labels, &self.const_labels, None);
                out.push_str(&format!(
                    "{name}_sum{base_lbl} {}\n",
                    format_prom_float(pt.sum)
                ));
                out.push_str(&format!("{name}_count{base_lbl} {}\n", pt.count));
            }
        }

        // 4. Optional FinOps cost & budget quota utilization gauges
        if let Some(gov) = finops {
            self.append_finops_metrics(&mut out, gov, now_ns);
        }

        // 5. Optional HDR Latency Percentile gauges (`quantile="0.5"`, `"0.95"`, `"0.99"`, `"0.999"`)
        if !hdr_series.is_empty() {
            let q_name = self.qualify_name("gen_ai_hdr_latency_microseconds");
            out.push_str(&format!(
                "# HELP {q_name} HDR tail latency quantiles in microseconds\n"
            ));
            out.push_str(&format!("# TYPE {q_name} gauge\n"));
            for (series_key, sum) in hdr_series {
                if sum.count == 0 {
                    continue;
                }
                let mut base = MetricLabels::new();
                base.insert("series".to_owned(), (*series_key).to_owned());
                for (q_str, val) in [
                    ("0.5", sum.p50),
                    ("0.9", sum.p90),
                    ("0.95", sum.p95),
                    ("0.99", sum.p99),
                    ("0.999", sum.p999),
                ] {
                    let lbl = render_labels(&base, &self.const_labels, Some(("quantile", q_str)));
                    out.push_str(&format!("{q_name}{lbl} {val}\n"));
                }
            }
        }

        if self.dialect == ExpositionDialect::OpenMetrics100 {
            out.push_str("# EOF\n");
        }
        out
    }

    pub fn format_snapshot(&self, snapshot: &MetricsSnapshot) -> String {
        self.format_all(snapshot, None, &[], snapshot.timestamp_unix_nano)
    }

    fn append_finops_metrics(
        &self,
        out: &mut String,
        gov: &FinOpsGovernanceEngine,
        now_ns: u64,
    ) {
        let cost_metric = self.qualify_name("gen_ai_finops_spend_usd");
        out.push_str(&format!(
            "# HELP {cost_metric} Cumulative attributed GenAI spend in USD by model\n"
        ));
        out.push_str(&format!("# TYPE {cost_metric} gauge\n"));
        for (model, agg) in gov.ledger.top_spenders(AttributionDimension::Model, 50) {
            let mut lbl_map = MetricLabels::new();
            lbl_map.insert("model".to_owned(), model);
            let lbl = render_labels(&lbl_map, &self.const_labels, None);
            out.push_str(&format!(
                "{cost_metric}{lbl} {}\n",
                format_prom_float(agg.total_usd())
            ));
        }

        let quota_metric = self.qualify_name("gen_ai_finops_quota_utilization_ratio");
        let rules = gov.budgets.list_rules();
        if !rules.is_empty() {
            out.push_str(&format!(
                "# HELP {quota_metric} Budget quota utilization ratio (0.0 to 1.0+)\n"
            ));
            out.push_str(&format!("# TYPE {quota_metric} gauge\n"));
            let global_verdict =
                gov.budgets.evaluate(&Default::default(), 0, now_ns, false);
            for ev in global_verdict.matched_evaluations {
                let mut lbl_map = MetricLabels::new();
                lbl_map.insert("rule_id".to_owned(), ev.rule_id);
                lbl_map.insert("scope".to_owned(), ev.scope_label);
                lbl_map.insert("period".to_owned(), ev.period.as_str().to_owned());
                let lbl = render_labels(&lbl_map, &self.const_labels, None);
                out.push_str(&format!(
                    "{quota_metric}{lbl} {}\n",
                    format_prom_float(ev.utilization_ratio)
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::collector::TraceCollector;
    use crate::observability::metrics::{GenAiMetricsRegistry, MetricsSpanProcessor};
    use crate::observability::semconv::{ChatSpanAttributes, GenAiSystem, GenAiTokenUsage};
    use std::sync::Arc;

    #[test]
    fn prometheus_and_openmetrics_formatters_emit_cumulative_buckets_and_eof() {
        let registry = Arc::new(GenAiMetricsRegistry::default());
        let collector = TraceCollector::default();
        collector.add_processor(Arc::new(MetricsSpanProcessor::new(Arc::clone(&registry))));

        let mut chat = ChatSpanAttributes::new(GenAiSystem::Anthropic, "claude-sonnet-4");
        chat.usage = Some(GenAiTokenUsage::new(500, 100));
        let span = collector.start_chat_span(None, &chat);
        span.end();

        let snap = registry.snapshot();
        let om = PrometheusExpositionFormatter::openmetrics().format_snapshot(&snap);
        assert!(om.contains("# TYPE gen_ai_client_token_usage counter"));
        assert!(om.contains("gen_ai_client_operation_duration_seconds_bucket{"));
        assert!(om.contains("le=\"+Inf\""));
        assert!(om.ends_with("# EOF\n"));
    }
}
