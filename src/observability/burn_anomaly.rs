//! EWMA, Welford Z-Score & CUSUM Token/Cost Burn-Rate Anomaly Detector.
//!
//! Detects runaway agent loops, sudden token/cost velocity surges, and abnormal
//! cost-per-invocation jumps across global, user, workflow, and session streams
//! using exponentially weighted moving averages (EWMA), online Welford variance,
//! and tabular upper-CUSUM change-point accumulation.

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

const NS_PER_MINUTE: f64 = 60_000_000_000.0;

/// Severity classification of a detected FinOps burn-rate anomaly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AnomalySeverity {
    Normal = 0,
    Elevated = 1,
    High = 2,
    Critical = 3,
}

impl AnomalySeverity {
    pub const fn is_anomalous(self) -> bool {
        !matches!(self, Self::Normal)
    }
}

/// Signal explaining which statistical detector triggered a burn-rate alert.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BurnAnomalyAlert {
    pub stream_key: String,
    pub timestamp_unix_nano: u64,
    pub severity: AnomalySeverity,
    pub observed_rate_nano_usd_per_min: f64,
    pub baseline_ewma_nano_usd_per_min: f64,
    pub z_score: f64,
    pub ewma_ratio: f64,
    pub cusum_score: f64,
    pub sample_count: u64,
    pub summary: String,
}

/// Statistical hyperparameters governing burn-rate anomaly detection.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BurnDetectorConfig {
    /// Duration of each tumbling rate aggregation bucket in nanoseconds (default 60s).
    pub bucket_width_ns: u64,
    /// Minimum baseline buckets required before Z-score/EWMA anomaly alerts activate.
    pub warmup_buckets: u64,
    /// Fast EWMA smoothing factor (`0 < alpha <= 1`, e.g. `0.35`).
    pub fast_ewma_alpha: f64,
    /// Slow baseline EWMA smoothing factor (`0 < alpha <= 1`, e.g. `0.08`).
    pub slow_ewma_alpha: f64,
    /// Z-score threshold for `Elevated` anomaly (default `2.5`).
    pub z_elevated: f64,
    /// Z-score threshold for `High` anomaly (default `3.5`).
    pub z_high: f64,
    /// Z-score threshold for `Critical` anomaly (default `5.0`).
    pub z_critical: f64,
    /// Minimum ratio `observed_rate / slow_ewma` required to avoid noisy alerts on tiny baselines.
    pub min_spike_multiplier: f64,
    /// Minimum absolute spend rate in nano-USD/min before firing alerts (noise floor).
    pub min_rate_floor_nano_usd_per_min: f64,
    /// Tabular CUSUM slack parameter `k` (in standard deviations, typically `0.5`) and decision interval `h` (`4.0`).
    pub cusum_slack_sigma: f64,
    pub cusum_threshold_sigma: f64,
}

impl Default for BurnDetectorConfig {
    fn default() -> Self {
        Self {
            bucket_width_ns: 60_000_000_000,
            warmup_buckets: 5,
            fast_ewma_alpha: 0.35,
            slow_ewma_alpha: 0.08,
            z_elevated: 2.5,
            z_high: 3.5,
            z_critical: 5.0,
            min_spike_multiplier: 2.0,
            min_rate_floor_nano_usd_per_min: 1_000_000.0, // $0.001 / min floor
            cusum_slack_sigma: 0.5,
            cusum_threshold_sigma: 4.0,
        }
    }
}

/// Per-stream online statistical tracker (Welford + Dual-EWMA + Upper-CUSUM).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StreamBurnTracker {
    active_bucket_idx: Option<u64>,
    active_bucket_spend_nano_usd: u64,
    completed_buckets: u64,
    welford_mean: f64,
    welford_m2: f64,
    fast_ewma: f64,
    slow_ewma: f64,
    upper_cusum: f64,
}

impl Default for StreamBurnTracker {
    fn default() -> Self {
        Self {
            active_bucket_idx: None,
            active_bucket_spend_nano_usd: 0,
            completed_buckets: 0,
            welford_mean: 0.0,
            welford_m2: 0.0,
            fast_ewma: 0.0,
            slow_ewma: 0.0,
            upper_cusum: 0.0,
        }
    }
}

impl StreamBurnTracker {
    fn welford_stddev(&self) -> f64 {
        if self.completed_buckets < 2 {
            0.0
        } else {
            (self.welford_m2 / ((self.completed_buckets - 1) as f64)).sqrt()
        }
    }

    fn ingest_completed_rate(&mut self, rate_per_min: f64, cfg: &BurnDetectorConfig) {
        self.completed_buckets = self.completed_buckets.saturating_add(1);
        let n = self.completed_buckets as f64;
        let delta = rate_per_min - self.welford_mean;
        self.welford_mean += delta / n;
        let delta2 = rate_per_min - self.welford_mean;
        self.welford_m2 += delta * delta2;

        if self.completed_buckets == 1 {
            self.fast_ewma = rate_per_min;
            self.slow_ewma = rate_per_min;
        } else {
            self.fast_ewma =
                cfg.fast_ewma_alpha * rate_per_min + (1.0 - cfg.fast_ewma_alpha) * self.fast_ewma;
            self.slow_ewma =
                cfg.slow_ewma_alpha * rate_per_min + (1.0 - cfg.slow_ewma_alpha) * self.slow_ewma;
        }
    }

    fn evaluate_rate(
        &mut self,
        stream_key: &str,
        rate_per_min: f64,
        timestamp_ns: u64,
        cfg: &BurnDetectorConfig,
    ) -> Option<BurnAnomalyAlert> {
        if self.completed_buckets < cfg.warmup_buckets
            || rate_per_min < cfg.min_rate_floor_nano_usd_per_min
        {
            return None;
        }

        let baseline = self.slow_ewma.max(self.welford_mean).max(1.0);
        let stddev = self.welford_stddev().max(baseline * 0.10);
        let z_score = (rate_per_min - self.welford_mean) / stddev;
        let ewma_ratio = rate_per_min / baseline;

        // Standardized tabular upper-CUSUM update
        let normalized_shift = z_score - cfg.cusum_slack_sigma;
        self.upper_cusum = (self.upper_cusum + normalized_shift).max(0.0);

        if ewma_ratio < cfg.min_spike_multiplier && self.upper_cusum < cfg.cusum_threshold_sigma {
            return None;
        }

        let severity = if z_score >= cfg.z_critical || ewma_ratio >= 8.0 {
            AnomalySeverity::Critical
        } else if z_score >= cfg.z_high
            || ewma_ratio >= 4.5
            || self.upper_cusum >= cfg.cusum_threshold_sigma * 1.5
        {
            AnomalySeverity::High
        } else if z_score >= cfg.z_elevated || self.upper_cusum >= cfg.cusum_threshold_sigma {
            AnomalySeverity::Elevated
        } else {
            AnomalySeverity::Normal
        };

        if !severity.is_anomalous() {
            return None;
        }

        let obs_usd = rate_per_min / 1_000_000_000.0;
        let base_usd = baseline / 1_000_000_000.0;
        Some(BurnAnomalyAlert {
            stream_key: stream_key.to_owned(),
            timestamp_unix_nano: timestamp_ns,
            severity,
            observed_rate_nano_usd_per_min: rate_per_min,
            baseline_ewma_nano_usd_per_min: baseline,
            z_score,
            ewma_ratio,
            cusum_score: self.upper_cusum,
            sample_count: self.completed_buckets,
            summary: format!(
                "FinOps burn anomaly on '{stream_key}': ${obs_usd:.4}/min vs baseline ${base_usd:.4}/min (z={z_score:.2}, ratio={ewma_ratio:.2}x, cusum={:.2})",
                self.upper_cusum
            ),
        })
    }
}

/// Snapshot of a monitored stream's current statistical baseline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamBaselineSnapshot {
    pub stream_key: String,
    pub completed_buckets: u64,
    pub mean_nano_usd_per_min: f64,
    pub stddev_nano_usd_per_min: f64,
    pub fast_ewma_nano_usd_per_min: f64,
    pub slow_ewma_nano_usd_per_min: f64,
    pub upper_cusum: f64,
}

/// Multi-stream EWMA / Z-Score / CUSUM FinOps Burn-Rate Anomaly Detector.
#[derive(Debug)]
pub struct BurnRateAnomalyDetector {
    config: BurnDetectorConfig,
    streams: Mutex<BTreeMap<String, StreamBurnTracker>>,
    recent_alerts: Mutex<Vec<BurnAnomalyAlert>>,
    max_recent_alerts: usize,
}

impl Default for BurnRateAnomalyDetector {
    fn default() -> Self {
        Self::new(BurnDetectorConfig::default(), 256)
    }
}

impl BurnRateAnomalyDetector {
    pub fn new(config: BurnDetectorConfig, max_recent_alerts: usize) -> Self {
        Self {
            config,
            streams: Mutex::new(BTreeMap::new()),
            recent_alerts: Mutex::new(Vec::new()),
            max_recent_alerts: max_recent_alerts.max(16),
        }
    }

    pub fn config(&self) -> &BurnDetectorConfig {
        &self.config
    }

    /// Observe `spend_nano_usd` on `stream_key` (e.g. `"global"`, `"user:alice"`, `"workflow:research"`)
    /// at `timestamp_ns`, returning a `BurnAnomalyAlert` if the active or newly rolled bucket breaches thresholds.
    pub fn observe(
        &self,
        stream_key: &str,
        spend_nano_usd: u64,
        timestamp_ns: u64,
    ) -> Option<BurnAnomalyAlert> {
        let width_ns = self.config.bucket_width_ns.max(1_000_000_000);
        let bucket_idx = timestamp_ns / width_ns;
        let buckets_per_min = NS_PER_MINUTE / (width_ns as f64);

        let mut streams = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        let tracker = streams.entry(stream_key.to_owned()).or_default();

        let mut alert: Option<BurnAnomalyAlert> = None;

        match tracker.active_bucket_idx {
            None => {
                tracker.active_bucket_idx = Some(bucket_idx);
                tracker.active_bucket_spend_nano_usd = spend_nano_usd;
            }
            Some(cur_idx) if bucket_idx == cur_idx => {
                tracker.active_bucket_spend_nano_usd = tracker
                    .active_bucket_spend_nano_usd
                    .saturating_add(spend_nano_usd);
                // Real-time mid-bucket spike detection before bucket even closes!
                let current_rate =
                    (tracker.active_bucket_spend_nano_usd as f64) * buckets_per_min;
                alert =
                    tracker.evaluate_rate(stream_key, current_rate, timestamp_ns, &self.config);
            }
            Some(cur_idx) if bucket_idx > cur_idx => {
                let closed_rate =
                    (tracker.active_bucket_spend_nano_usd as f64) * buckets_per_min;
                let closed_alert = tracker.evaluate_rate(
                    stream_key,
                    closed_rate,
                    cur_idx.saturating_mul(width_ns),
                    &self.config,
                );
                tracker.ingest_completed_rate(closed_rate, &self.config);

                // Fill up to 10 idle zero-spend gap buckets so long idle periods decay baseline cleanly
                let gap = (bucket_idx - cur_idx - 1).min(10);
                for _ in 0..gap {
                    tracker.ingest_completed_rate(0.0, &self.config);
                }

                tracker.active_bucket_idx = Some(bucket_idx);
                tracker.active_bucket_spend_nano_usd = spend_nano_usd;

                let new_rate = (spend_nano_usd as f64) * buckets_per_min;
                let new_alert =
                    tracker.evaluate_rate(stream_key, new_rate, timestamp_ns, &self.config);
                alert = match (closed_alert, new_alert) {
                    (Some(a), Some(b)) => {
                        if b.severity >= a.severity {
                            Some(b)
                        } else {
                            Some(a)
                        }
                    }
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
            }
            Some(_) => {
                // Out-of-order slightly late span; fold into active bucket without resetting clock
                tracker.active_bucket_spend_nano_usd = tracker
                    .active_bucket_spend_nano_usd
                    .saturating_add(spend_nano_usd);
            }
        }

        if let Some(ref fired) = alert {
            let mut recent = self.recent_alerts.lock().unwrap_or_else(|e| e.into_inner());
            if recent.len() >= self.max_recent_alerts {
                recent.remove(0);
            }
            recent.push(fired.clone());
        }
        alert
    }

    pub fn stream_baseline(&self, stream_key: &str) -> Option<StreamBaselineSnapshot> {
        let streams = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        let t = streams.get(stream_key)?;
        Some(StreamBaselineSnapshot {
            stream_key: stream_key.to_owned(),
            completed_buckets: t.completed_buckets,
            mean_nano_usd_per_min: t.welford_mean,
            stddev_nano_usd_per_min: t.welford_stddev(),
            fast_ewma_nano_usd_per_min: t.fast_ewma,
            slow_ewma_nano_usd_per_min: t.slow_ewma,
            upper_cusum: t.upper_cusum,
        })
    }

    pub fn recent_alerts(&self) -> Vec<BurnAnomalyAlert> {
        self.recent_alerts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ewma_zscore_detector_flags_sudden_runaway_spend_spike() {
        let detector = BurnRateAnomalyDetector::default();
        let minute_ns = 60_000_000_000u64;

        // Warm up 8 minutes of steady ~$0.02/min baseline with slight variance
        for m in 0..8u64 {
            let jitter = if m % 2 == 0 { 19_000_000 } else { 21_000_000 };
            let alert = detector.observe("workflow:code_review", jitter, m * minute_ns + 100);
            assert!(alert.is_none());
        }

        // Minute 8: runaway loop burns $0.35 in a single minute (~17.5x baseline!)
        let spike = detector
            .observe("workflow:code_review", 350_000_000, 8 * minute_ns + 500)
            .expect("spike must trigger burn anomaly");
        assert!(spike.severity >= AnomalySeverity::High);
        assert!(spike.z_score > 3.5);
        assert!(spike.ewma_ratio > 10.0);
    }
}
