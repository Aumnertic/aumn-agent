//! Multi-Resolution Tumbling & Sliding Window Time-Series Aggregator (`TelemetryTimeSeriesAggregator`).
//!
//! Pairs `HdrLatencyHistogram` percentiles (`p50`, `p95`, `p99`, `p99.9`) with
//! TTFT/TPOT streaming latency, request/error throughput, and token velocity
//! across `1m`, `5m`, `1h`, and `1d` tumbling buckets and arbitrary sliding lookbacks.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::observability::collector::SpanProcessor;
use crate::observability::hdr_histogram::{HdrLatencyHistogram, LatencyPercentileSummary};
use crate::observability::semconv::{
    AttributeValue, GEN_AI_SERVER_TPOT_MS, GEN_AI_SERVER_TTFT_MS,
};
use crate::observability::span::SpanData;

const NS_PER_SECOND: u64 = 1_000_000_000;

/// Supported time-series rollup resolutions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum RollupResolution {
    OneMinute,
    FiveMinutes,
    OneHour,
    OneDay,
}

impl RollupResolution {
    pub const ALL: [Self; 4] = [
        Self::OneMinute,
        Self::FiveMinutes,
        Self::OneHour,
        Self::OneDay,
    ];

    pub const fn width_ns(self) -> u64 {
        match self {
            Self::OneMinute => 60 * NS_PER_SECOND,
            Self::FiveMinutes => 300 * NS_PER_SECOND,
            Self::OneHour => 3_600 * NS_PER_SECOND,
            Self::OneDay => 86_400 * NS_PER_SECOND,
        }
    }

    pub const fn max_retained_buckets(self) -> usize {
        match self {
            Self::OneMinute => 240,    // 4 hours at 1m resolution
            Self::FiveMinutes => 288,  // 24 hours at 5m resolution
            Self::OneHour => 168,      // 7 days at 1h resolution
            Self::OneDay => 90,        // 90 days at 1d resolution
        }
    }
}

/// Exportable time-series data point summarizing latency percentiles, TTFT, errors, and token rate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimeSeriesBucketPoint {
    pub resolution: RollupResolution,
    pub bucket_start_unix_nano: u64,
    pub bucket_end_unix_nano: u64,
    pub request_count: u64,
    pub error_count: u64,
    pub error_rate: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub latency_micros: LatencyPercentileSummary,
    pub ttft_micros: LatencyPercentileSummary,
    pub tpot_micros: LatencyPercentileSummary,
}

#[derive(Debug, Clone)]
struct MutableTimeBucket {
    request_count: u64,
    error_count: u64,
    input_tokens: u64,
    output_tokens: u64,
    latency_hist: HdrLatencyHistogram,
    ttft_hist: HdrLatencyHistogram,
    tpot_hist: HdrLatencyHistogram,
}

impl Default for MutableTimeBucket {
    fn default() -> Self {
        Self {
            request_count: 0,
            error_count: 0,
            input_tokens: 0,
            output_tokens: 0,
            latency_hist: HdrLatencyHistogram::with_precision(6, 3_600_000_000),
            ttft_hist: HdrLatencyHistogram::with_precision(6, 600_000_000),
            tpot_hist: HdrLatencyHistogram::with_precision(6, 60_000_000),
        }
    }
}

impl MutableTimeBucket {
    fn merge_from(&mut self, other: &Self) {
        self.request_count = self.request_count.saturating_add(other.request_count);
        self.error_count = self.error_count.saturating_add(other.error_count);
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        let _ = self.latency_hist.merge(&other.latency_hist);
        let _ = self.ttft_hist.merge(&other.ttft_hist);
        let _ = self.tpot_hist.merge(&other.tpot_hist);
    }

    fn to_point(&self, resolution: RollupResolution, bucket_idx: u64) -> TimeSeriesBucketPoint {
        let width = resolution.width_ns();
        let start = bucket_idx.saturating_mul(width);
        let err_rate = if self.request_count == 0 {
            0.0
        } else {
            (self.error_count as f64) / (self.request_count as f64)
        };
        TimeSeriesBucketPoint {
            resolution,
            bucket_start_unix_nano: start,
            bucket_end_unix_nano: start.saturating_add(width),
            request_count: self.request_count,
            error_count: self.error_count,
            error_rate: err_rate,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            latency_micros: self.latency_hist.summary(),
            ttft_micros: self.ttft_hist.summary(),
            tpot_micros: self.tpot_hist.summary(),
        }
    }
}

/// Thread-safe Multi-Resolution HDR Latency & Throughput Time-Series Aggregator.
#[derive(Debug, Default)]
pub struct TelemetryTimeSeriesAggregator {
    /// Keyed by `(series_key, resolution) -> BTreeMap<bucket_idx, MutableTimeBucket>`
    series: Mutex<BTreeMap<(String, RollupResolution), BTreeMap<u64, MutableTimeBucket>>>,
}

impl TelemetryTimeSeriesAggregator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ingest a completed `SpanData`, updating `"global"` and `"op:<operation>"` / `"model:<model>"` series.
    pub fn record_span(&self, span: &SpanData) {
        let summary = span.extract_genai_summary();
        let duration_us = span.duration_ns() / 1_000;
        let ttft_us = span
            .attributes
            .get(GEN_AI_SERVER_TTFT_MS)
            .and_then(AttributeValue::as_f64)
            .map(|ms| (ms * 1_000.0).round().max(0.0) as u64);
        let tpot_us = span
            .attributes
            .get(GEN_AI_SERVER_TPOT_MS)
            .and_then(AttributeValue::as_f64)
            .map(|ms| (ms * 1_000.0).round().max(0.0) as u64);
        let is_err = span.status.is_error();

        let mut keys = vec!["global".to_owned()];
        if let Some(ref op) = summary.operation {
            keys.push(format!("op:{op}"));
        }
        if let Some(ref model) = summary.model {
            keys.push(format!("model:{model}"));
        }

        for key in keys {
            self.record_observation(
                &key,
                span.end_time_unix_nano,
                duration_us,
                ttft_us,
                tpot_us,
                summary.usage.input_tokens,
                summary.usage.output_tokens,
                is_err,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_observation(
        &self,
        series_key: &str,
        timestamp_ns: u64,
        duration_micros: u64,
        ttft_micros: Option<u64>,
        tpot_micros: Option<u64>,
        input_tokens: u64,
        output_tokens: u64,
        is_error: bool,
    ) {
        let mut guard = self.series.lock().unwrap_or_else(|e| e.into_inner());
        for res in RollupResolution::ALL {
            let bucket_idx = timestamp_ns / res.width_ns();
            let timeline = guard.entry((series_key.to_owned(), res)).or_default();
            let bucket = timeline.entry(bucket_idx).or_default();
            bucket.request_count = bucket.request_count.saturating_add(1);
            if is_error {
                bucket.error_count = bucket.error_count.saturating_add(1);
            }
            bucket.input_tokens = bucket.input_tokens.saturating_add(input_tokens);
            bucket.output_tokens = bucket.output_tokens.saturating_add(output_tokens);
            bucket.latency_hist.record(duration_micros);
            if let Some(ttft) = ttft_micros {
                bucket.ttft_hist.record(ttft);
            }
            if let Some(tpot) = tpot_micros {
                bucket.tpot_hist.record(tpot);
            }

            let cap = res.max_retained_buckets();
            while timeline.len() > cap {
                if let Some(&oldest_key) = timeline.keys().next() {
                    timeline.remove(&oldest_key);
                } else {
                    break;
                }
            }
        }
    }

    /// Query ordered tumbling-window points for `series_key` at `resolution` intersecting `[since_ns, until_ns]`.
    pub fn query_series(
        &self,
        series_key: &str,
        resolution: RollupResolution,
        since_ns: u64,
        until_ns: u64,
    ) -> Vec<TimeSeriesBucketPoint> {
        let min_b = since_ns / resolution.width_ns();
        let max_b = until_ns / resolution.width_ns();
        let guard = self.series.lock().unwrap_or_else(|e| e.into_inner());
        let Some(timeline) = guard.get(&(series_key.to_owned(), resolution)) else {
            return Vec::new();
        };
        timeline
            .range(min_b..=max_b)
            .map(|(&b_idx, bucket)| bucket.to_point(resolution, b_idx))
            .collect()
    }

    /// Losslessly merge HDR histograms across a sliding window `[since_ns, until_ns]` at `resolution`
    /// to compute exact window-wide `p50/p95/p99` percentiles without averaging percentiles!
    pub fn sliding_window_summary(
        &self,
        series_key: &str,
        resolution: RollupResolution,
        since_ns: u64,
        until_ns: u64,
    ) -> TimeSeriesBucketPoint {
        let min_b = since_ns / resolution.width_ns();
        let max_b = until_ns / resolution.width_ns();
        let guard = self.series.lock().unwrap_or_else(|e| e.into_inner());
        let mut merged = MutableTimeBucket::default();
        if let Some(timeline) = guard.get(&(series_key.to_owned(), resolution)) {
            for (_, bucket) in timeline.range(min_b..=max_b) {
                merged.merge_from(bucket);
            }
        }
        let mut pt = merged.to_point(resolution, min_b);
        pt.bucket_start_unix_nano = since_ns;
        pt.bucket_end_unix_nano = until_ns;
        pt
    }
}

/// `SpanProcessor` feeding completed spans into `TelemetryTimeSeriesAggregator`.
#[derive(Debug, Clone)]
pub struct TimeSeriesSpanProcessor {
    aggregator: Arc<TelemetryTimeSeriesAggregator>,
}

impl TimeSeriesSpanProcessor {
    pub fn new(aggregator: Arc<TelemetryTimeSeriesAggregator>) -> Self {
        Self { aggregator }
    }
}

impl SpanProcessor for TimeSeriesSpanProcessor {
    fn on_end(&self, span: &SpanData) {
        self.aggregator.record_span(span);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeseries_aggregator_merges_hdr_buckets_across_sliding_windows() {
        let agg = TelemetryTimeSeriesAggregator::new();
        let min_ns = 60 * NS_PER_SECOND;
        for i in 1..=100u64 {
            let bucket_ts = (i % 5) * min_ns + 1_000;
            agg.record_observation(
                "model:claude-sonnet-4",
                bucket_ts,
                i * 10_000, // 10ms .. 1000ms
                Some(i * 1_000),
                None,
                500,
                100,
                i > 95,
            );
        }

        let series = agg.query_series(
            "model:claude-sonnet-4",
            RollupResolution::OneMinute,
            0,
            10 * min_ns,
        );
        assert_eq!(series.len(), 5);

        let merged = agg.sliding_window_summary(
            "model:claude-sonnet-4",
            RollupResolution::OneMinute,
            0,
            10 * min_ns,
        );
        assert_eq!(merged.request_count, 100);
        assert_eq!(merged.error_count, 5);
        assert!(merged.latency_micros.p95 >= 900_000);
    }
}
