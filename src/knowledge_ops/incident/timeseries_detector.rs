//! Metric Time-Series Seasonal Decomposition, Page's Two-Sided CUSUM Change-Point
//! Detector & Resource Saturation Forecaster.
//!
//! Removes periodic diurnal/intra-hour seasonal baselines via robust median &
//! Median Absolute Deviation (MAD) bucket decomposition, runs Page's two-sided
//! tabular CUSUM sequential change-point algorithm on deseasonalized z-residuals
//! to pinpoint exact step shifts, detects linear resource-leak saturation (e.g.
//! memory/disk exhaustion ETA), and computes lead-lag precedence across metrics.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Single timestamped scalar telemetry observation.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MetricPoint {
    pub timestamp_epoch_secs: i64,
    pub value: f64,
}

/// Named server/service telemetry stream (e.g. `cpu_usage_pct`, `db_pool_wait_ms`, `rss_bytes`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricSeries {
    pub metric_name: String,
    pub service_unit: String,
    pub points: Vec<MetricPoint>,
    /// Optional hard capacity ceiling (e.g. `100.0` for `%`, container memory limit bytes) for ETA forecasting.
    pub saturation_limit: Option<f64>,
}

impl MetricSeries {
    pub fn new(
        metric_name: impl Into<String>,
        service_unit: impl Into<String>,
        mut points: Vec<MetricPoint>,
    ) -> Self {
        points.sort_by_key(|p| p.timestamp_epoch_secs);
        Self {
            metric_name: metric_name.into(),
            service_unit: service_unit.into(),
            points,
            saturation_limit: None,
        }
    }

    pub fn with_saturation_limit(mut self, limit: f64) -> Self {
        self.saturation_limit = Some(limit);
        self
    }
}

/// Direction and structural regime of a detected metric change-point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChangeDirection {
    StepIncrease,
    StepDecrease,
    MonotonicLeakTrend,
}

/// Detected sequential change-point or impending resource exhaustion event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricChangePoint {
    pub metric_name: String,
    pub service_unit: String,
    /// Estimated onset timestamp where the CUSUM drift first departed zero prior to alarm trigger.
    pub onset_epoch_secs: i64,
    /// Timestamp where cumulative sum crossed decision threshold `h`.
    pub alarm_epoch_secs: i64,
    pub direction: ChangeDirection,
    pub pre_change_mean: f64,
    pub post_change_mean: f64,
    pub peak_cusum_statistic: f64,
    pub magnitude_z: f64,
    /// Forecasted Unix timestamp when a linear trend reaches `saturation_limit`, if applicable.
    pub predicted_exhaustion_epoch_secs: Option<i64>,
}

/// Lead-lag precedence link indicating `leading_metric` shifted before `lagging_metric`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricLeadLagEdge {
    pub leading_service: String,
    pub leading_metric: String,
    pub lagging_service: String,
    pub lagging_metric: String,
    pub lead_seconds: i64,
    pub pearson_r_at_lag: f64,
}

/// Configuration for robust seasonal decomposition and tabular CUSUM detection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimeSeriesDetectorConfig {
    /// Seasonal cycle period in seconds (e.g. `86_400` diurnal or `3_600` hourly; `0` disables seasonal folding).
    pub seasonal_period_secs: i64,
    /// Number of phase bins per seasonal cycle (e.g. `24` for hourly bins across a day).
    pub seasonal_phase_bins: usize,
    /// Tabular CUSUM slack / reference parameter `k` (in standard deviations; `0.5` detects `1.0 sigma` shifts).
    pub cusum_slack_k: f64,
    /// Tabular CUSUM decision interval threshold `h` (typically `4.0` to `5.0`).
    pub cusum_threshold_h: f64,
    /// Minimum sample count required to run change-point analysis.
    pub min_points: usize,
    /// Minimum R^2 coefficient of determination required to flag a monotonic leak trend toward `saturation_limit`.
    pub min_leak_r_squared: f64,
}

impl Default for TimeSeriesDetectorConfig {
    fn default() -> Self {
        Self {
            seasonal_period_secs: 3_600,
            seasonal_phase_bins: 12,
            cusum_slack_k: 0.5,
            cusum_threshold_h: 4.5,
            min_points: 10,
            min_leak_r_squared: 0.85,
        }
    }
}

/// Robust seasonal + Page's two-sided CUSUM time-series anomaly detector.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TimeSeriesAnomalyDetector {
    pub config: TimeSeriesDetectorConfig,
}

impl TimeSeriesAnomalyDetector {
    pub fn new(config: TimeSeriesDetectorConfig) -> Self {
        Self { config }
    }

    /// Runs robust seasonal residualization, two-sided tabular CUSUM, and saturation slope forecasting on `series`.
    pub fn analyze_series(&self, series: &MetricSeries) -> Vec<MetricChangePoint> {
        let pts = &series.points;
        if pts.len() < self.config.min_points {
            return Vec::new();
        }

        let residuals = self.compute_seasonal_z_residuals(pts);
        let mut events = self.run_two_sided_cusum(series, pts, &residuals);

        if let Some(leak_cp) = self.detect_saturation_leak(series, pts) {
            events.push(leak_cp);
        }

        events.sort_by_key(|e| e.onset_epoch_secs);
        events
    }

    /// Analyzes multiple metric streams and extracts temporal lead-lag relationships among detected shifts.
    pub fn analyze_fleet(
        &self,
        streams: &[MetricSeries],
        max_lag_secs: i64,
    ) -> (Vec<MetricChangePoint>, Vec<MetricLeadLagEdge>) {
        let mut all_cps = Vec::new();
        for s in streams {
            all_cps.extend(self.analyze_series(s));
        }
        all_cps.sort_by_key(|cp| cp.onset_epoch_secs);

        let mut edges = Vec::new();
        // Compare earliest change-point per series to identify causal precedence chain
        let mut earliest_by_key: Vec<&MetricChangePoint> = Vec::new();
        for cp in &all_cps {
            if !earliest_by_key
                .iter()
                .any(|e| e.service_unit == cp.service_unit && e.metric_name == cp.metric_name)
            {
                earliest_by_key.push(cp);
            }
        }

        for i in 0..earliest_by_key.len() {
            for j in (i + 1)..earliest_by_key.len() {
                let lead = earliest_by_key[i];
                let lag = earliest_by_key[j];
                let dt = lag.onset_epoch_secs - lead.onset_epoch_secs;
                if dt > 0 && dt <= max_lag_secs {
                    let s_lead = streams
                        .iter()
                        .find(|s| s.service_unit == lead.service_unit && s.metric_name == lead.metric_name);
                    let s_lag = streams
                        .iter()
                        .find(|s| s.service_unit == lag.service_unit && s.metric_name == lag.metric_name);
                    let corr = match (s_lead, s_lag) {
                        (Some(a), Some(b)) => lagged_correlation(&a.points, &b.points, dt),
                        _ => 0.0,
                    };
                    edges.push(MetricLeadLagEdge {
                        leading_service: lead.service_unit.clone(),
                        leading_metric: lead.metric_name.clone(),
                        lagging_service: lag.service_unit.clone(),
                        lagging_metric: lag.metric_name.clone(),
                        lead_seconds: dt,
                        pearson_r_at_lag: corr,
                    });
                }
            }
        }

        (all_cps, edges)
    }

    fn compute_seasonal_z_residuals(&self, pts: &[MetricPoint]) -> Vec<f64> {
        // Use initial 65% of stream as baseline reference so a massive tail outage doesn't skew baseline mean/MAD
        let ref_end = ((pts.len() * 65) / 100).max(5).min(pts.len());
        let ref_pts = &pts[..ref_end];

        let global_vals: Vec<f64> = ref_pts.iter().map(|p| p.value).collect();
        let global_med = robust_median(&global_vals);
        let global_sigma = robust_mad_sigma(&global_vals, global_med);

        let use_seasonal = self.config.seasonal_period_secs > 0
            && self.config.seasonal_phase_bins >= 2
            && pts.len() >= self.config.seasonal_phase_bins * 2;

        if !use_seasonal {
            return pts
                .iter()
                .map(|p| (p.value - global_med) / global_sigma)
                .collect();
        }

        let period = self.config.seasonal_period_secs;
        let bins = self.config.seasonal_phase_bins;
        let mut phase_buckets: BTreeMap<usize, Vec<f64>> = BTreeMap::new();
        for p in ref_pts {
            let bin = phase_bin_index(p.timestamp_epoch_secs, period, bins);
            phase_buckets.entry(bin).or_default().push(p.value);
        }

        let mut phase_stats: BTreeMap<usize, (f64, f64)> = BTreeMap::new();
        for (bin, vals) in phase_buckets {
            if vals.len() >= 2 {
                let med = robust_median(&vals);
                // Blend local bin MAD with global sigma floor so flat bins don't explode z-scores
                let sig = robust_mad_sigma(&vals, med).max(global_sigma * 0.5);
                phase_stats.insert(bin, (med, sig));
            }
        }

        pts.iter()
            .map(|p| {
                let bin = phase_bin_index(p.timestamp_epoch_secs, period, bins);
                let (med, sig) = phase_stats
                    .get(&bin)
                    .copied()
                    .unwrap_or((global_med, global_sigma));
                (p.value - med) / sig
            })
            .collect()
    }

    fn run_two_sided_cusum(
        &self,
        series: &MetricSeries,
        pts: &[MetricPoint],
        z_residuals: &[f64],
    ) -> Vec<MetricChangePoint> {
        let k = self.config.cusum_slack_k;
        let h = self.config.cusum_threshold_h;

        let mut s_pos = 0.0_f64;
        let mut s_neg = 0.0_f64;
        let mut pos_onset_idx = 0usize;
        let mut neg_onset_idx = 0usize;
        let mut last_alarm_idx: Option<usize> = None;
        let mut detected = Vec::new();

        for (idx, &z) in z_residuals.iter().enumerate() {
            if s_pos == 0.0 {
                pos_onset_idx = idx;
            }
            if s_neg == 0.0 {
                neg_onset_idx = idx;
            }

            s_pos = (s_pos + z - k).max(0.0);
            s_neg = (s_neg - z - k).max(0.0);

            // Cooldown of at least 4 samples between consecutive change-points on the same stream
            let past_cooldown = last_alarm_idx.is_none_or(|prev| idx >= prev + 4);
            if !past_cooldown {
                continue;
            }

            if s_pos >= h || s_neg >= h {
                let is_up = s_pos >= s_neg;
                let onset_idx = if is_up { pos_onset_idx } else { neg_onset_idx };
                let peak_stat = if is_up { s_pos } else { s_neg };

                let pre_slice = &pts[..onset_idx.max(1)];
                let post_end = (idx + 4).min(pts.len());
                let post_slice = &pts[onset_idx..post_end];

                let pre_mean =
                    pre_slice.iter().map(|p| p.value).sum::<f64>() / (pre_slice.len() as f64);
                let post_mean =
                    post_slice.iter().map(|p| p.value).sum::<f64>() / (post_slice.len() as f64);
                let mag_z = z_residuals[onset_idx..post_end]
                    .iter()
                    .map(|v| v.abs())
                    .fold(0.0_f64, f64::max);

                detected.push(MetricChangePoint {
                    metric_name: series.metric_name.clone(),
                    service_unit: series.service_unit.clone(),
                    onset_epoch_secs: pts[onset_idx].timestamp_epoch_secs,
                    alarm_epoch_secs: pts[idx].timestamp_epoch_secs,
                    direction: if is_up {
                        ChangeDirection::StepIncrease
                    } else {
                        ChangeDirection::StepDecrease
                    },
                    pre_change_mean: pre_mean,
                    post_change_mean: post_mean,
                    peak_cusum_statistic: peak_stat,
                    magnitude_z: mag_z,
                    predicted_exhaustion_epoch_secs: None,
                });

                // Reset accumulators to detect subsequent regime shifts or recoveries
                s_pos = 0.0;
                s_neg = 0.0;
                last_alarm_idx = Some(idx);
            }
        }

        detected
    }

    fn detect_saturation_leak(
        &self,
        series: &MetricSeries,
        pts: &[MetricPoint],
    ) -> Option<MetricChangePoint> {
        let limit = series.saturation_limit?;
        let n = pts.len() as f64;
        let t0 = pts[0].timestamp_epoch_secs as f64;

        let xs: Vec<f64> = pts
            .iter()
            .map(|p| (p.timestamp_epoch_secs as f64) - t0)
            .collect();
        let ys: Vec<f64> = pts.iter().map(|p| p.value).collect();

        let mean_x = xs.iter().sum::<f64>() / n;
        let mean_y = ys.iter().sum::<f64>() / n;

        let mut cov_xy = 0.0;
        let mut var_x = 0.0;
        let mut var_y = 0.0;
        for (&x, &y) in xs.iter().zip(ys.iter()) {
            let dx = x - mean_x;
            let dy = y - mean_y;
            cov_xy += dx * dy;
            var_x += dx * dx;
            var_y += dy * dy;
        }
        if var_x <= 1e-9 || var_y <= 1e-9 {
            return None;
        }

        let slope_per_sec = cov_xy / var_x;
        if slope_per_sec <= 0.0 {
            return None;
        }
        let r_sq = (cov_xy * cov_xy) / (var_x * var_y);
        if r_sq < self.config.min_leak_r_squared {
            return None;
        }

        let last_pt = pts.last()?;
        let remaining_headroom = (limit - last_pt.value).max(0.0);
        let eta_secs = (remaining_headroom / slope_per_sec).round() as i64;
        // Surface leak warning if exhaustion occurs within 48 hours
        if eta_secs > 48 * 3_600 {
            return None;
        }

        Some(MetricChangePoint {
            metric_name: series.metric_name.clone(),
            service_unit: series.service_unit.clone(),
            onset_epoch_secs: pts[0].timestamp_epoch_secs,
            alarm_epoch_secs: last_pt.timestamp_epoch_secs,
            direction: ChangeDirection::MonotonicLeakTrend,
            pre_change_mean: pts[0].value,
            post_change_mean: last_pt.value,
            peak_cusum_statistic: r_sq * 10.0,
            magnitude_z: r_sq * 5.0,
            predicted_exhaustion_epoch_secs: Some(last_pt.timestamp_epoch_secs + eta_secs),
        })
    }
}

fn phase_bin_index(ts_secs: i64, period_secs: i64, bins: usize) -> usize {
    let phase = ts_secs.rem_euclid(period_secs) as f64 / (period_secs as f64);
    ((phase * (bins as f64)).floor() as usize).min(bins - 1)
}

fn robust_median(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        0.5 * (sorted[mid - 1] + sorted[mid])
    }
}

fn robust_mad_sigma(values: &[f64], median: f64) -> f64 {
    let abs_devs: Vec<f64> = values.iter().map(|v| (v - median).abs()).collect();
    let mad = robust_median(&abs_devs);
    // Gaussian consistency constant 1.4826 * MAD, floored by empirical std * 0.25 or 1e-3
    let sigma_mad = 1.4826 * mad;
    if sigma_mad > 1e-4 {
        sigma_mad
    } else {
        let mean = values.iter().sum::<f64>() / (values.len().max(1) as f64);
        let var = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>()
            / (values.len().max(1) as f64);
        var.sqrt().max(1e-3)
    }
}

fn lagged_correlation(lead: &[MetricPoint], lag: &[MetricPoint], dt_secs: i64) -> f64 {
    if lead.len() < 4 || lag.len() < 4 {
        return 0.0;
    }
    let lag_map: BTreeMap<i64, f64> = lag
        .iter()
        .map(|p| (p.timestamp_epoch_secs, p.value))
        .collect();

    let mut pairs = Vec::new();
    for p in lead {
        let target_ts = p.timestamp_epoch_secs + dt_secs;
        if let Some((&found_ts, &val_b)) = lag_map.range(target_ts - 30..=target_ts + 30).next() {
            let _ = found_ts;
            pairs.push((p.value, val_b));
        }
    }
    if pairs.len() < 4 {
        return 0.0;
    }
    let n = pairs.len() as f64;
    let mx = pairs.iter().map(|(x, _)| *x).sum::<f64>() / n;
    let my = pairs.iter().map(|(_, y)| *y).sum::<f64>() / n;
    let mut num = 0.0;
    let mut dx2 = 0.0;
    let mut dy2 = 0.0;
    for (x, y) in pairs {
        num += (x - mx) * (y - my);
        dx2 += (x - mx).powi(2);
        dy2 += (y - my).powi(2);
    }
    let denom = (dx2 * dy2).sqrt();
    if denom <= 1e-12 {
        0.0
    } else {
        (num / denom).clamp(-1.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_cusum_step_shift_lead_lag_precedence_and_memory_leak_exhaustion_eta() {
        let detector = TimeSeriesAnomalyDetector::new(TimeSeriesDetectorConfig {
            seasonal_period_secs: 0,
            ..TimeSeriesDetectorConfig::default()
        });

        // Upstream DB latency jumps at t = 600s
        let mut db_pts = Vec::new();
        // Downstream API latency jumps 120s later at t = 720s
        let mut api_pts = Vec::new();

        for step in 0..20 {
            let ts = step * 60;
            let jitter = if step % 2 == 0 { 0.4 } else { -0.4 };
            let db_val = if ts >= 600 { 145.0 + jitter } else { 12.0 + jitter };
            let api_val = if ts >= 720 { 310.0 + jitter } else { 28.0 + jitter };
            db_pts.push(MetricPoint {
                timestamp_epoch_secs: ts,
                value: db_val,
            });
            api_pts.push(MetricPoint {
                timestamp_epoch_secs: ts,
                value: api_val,
            });
        }

        let db_series = MetricSeries::new("query_p99_ms", "postgres", db_pts);
        let api_series = MetricSeries::new("http_p99_ms", "checkout-api", api_pts);

        let (cps, edges) = detector.analyze_fleet(&[db_series, api_series], 300);
        assert!(cps.len() >= 2);
        assert_eq!(cps[0].service_unit, "postgres");
        assert_eq!(cps[0].direction, ChangeDirection::StepIncrease);
        assert!(!edges.is_empty());
        assert_eq!(edges[0].leading_service, "postgres");
        assert_eq!(edges[0].lagging_service, "checkout-api");

        // Monotonic RSS memory leak toward 8 GiB container limit
        let leak_pts: Vec<MetricPoint> = (0..15)
            .map(|i| MetricPoint {
                timestamp_epoch_secs: i * 300,
                value: 4_000.0 + (i as f64) * 250.0, // +250 MiB every 5 minutes
            })
            .collect();
        let mem_series =
            MetricSeries::new("rss_mib", "worker", leak_pts).with_saturation_limit(8_192.0);
        let mem_cps = detector.analyze_series(&mem_series);
        let leak = mem_cps
            .iter()
            .find(|c| c.direction == ChangeDirection::MonotonicLeakTrend)
            .expect("leak trend");
        assert!(leak.predicted_exhaustion_epoch_secs.unwrap() > 14 * 300);
    }
}
