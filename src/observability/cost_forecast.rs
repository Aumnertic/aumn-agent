//! Holt Linear Trend & Diurnal Spend Forecaster (`FinOpsCostForecaster`).
//!
//! Fits double exponential smoothing (level `L_t` + trend `B_t`) and 24-hour
//! hour-of-day seasonal multipliers over hourly FinOps spend series to project
//! end-of-day, end-of-week, and end-of-month spend, confidence intervals, and
//! exact estimated time-to-budget-exhaustion.

use serde::{Deserialize, Serialize};

use crate::observability::cost_calculator::NANO_USD_PER_DOLLAR;
use crate::observability::finops_store::HourlySpendPoint;

const NS_PER_HOUR: u64 = 3_600 * 1_000_000_000;

/// Hyperparameters for Holt linear trend + diurnal seasonal spend forecasting.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ForecastConfig {
    /// Level smoothing coefficient `alpha` in `(0.0, 1.0]` (default `0.30`).
    pub level_alpha: f64,
    /// Trend slope smoothing coefficient `beta` in `(0.0, 1.0]` (default `0.10`).
    pub trend_beta: f64,
    /// Trend damping factor `phi` in `(0.5, 1.0]` preventing runaway multi-week trend extrapolation (default `0.96`).
    pub trend_damping_phi: f64,
    /// Enable 24-hour diurnal hour-of-day seasonality weighting when >= 48 hourly observations exist.
    pub use_diurnal_seasonality: bool,
}

impl Default for ForecastConfig {
    fn default() -> Self {
        Self {
            level_alpha: 0.30,
            trend_beta: 0.10,
            trend_damping_phi: 0.96,
            use_diurnal_seasonality: true,
        }
    }
}

/// Forecasted spend projection over a requested horizon of future hours.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpendForecastReport {
    pub observed_hours: usize,
    pub horizon_hours: usize,
    pub current_level_nano_usd_per_hr: f64,
    pub current_trend_nano_usd_per_hr2: f64,
    pub projected_additional_nano_usd: u64,
    pub lower_95_additional_nano_usd: u64,
    pub upper_95_additional_nano_usd: u64,
    /// Hourly projected spend curve for `h = 1..=horizon_hours`.
    pub hourly_projections_nano_usd: Vec<u64>,
    /// If a remaining budget was supplied, estimated hours until exhaustion (`None` if safe beyond horizon).
    pub estimated_hours_to_exhaustion: Option<f64>,
    pub estimated_exhaustion_unix_nano: Option<u64>,
}

impl SpendForecastReport {
    pub fn projected_additional_usd(&self) -> f64 {
        (self.projected_additional_nano_usd as f64) / (NANO_USD_PER_DOLLAR as f64)
    }

    pub fn upper_95_additional_usd(&self) -> f64 {
        (self.upper_95_additional_nano_usd as f64) / (NANO_USD_PER_DOLLAR as f64)
    }
}

/// Holt Damped-Trend + Diurnal Seasonality FinOps Forecaster.
#[derive(Debug, Clone)]
pub struct FinOpsCostForecaster {
    config: ForecastConfig,
}

impl Default for FinOpsCostForecaster {
    fn default() -> Self {
        Self::new(ForecastConfig::default())
    }
}

impl FinOpsCostForecaster {
    pub const fn new(config: ForecastConfig) -> Self {
        Self { config }
    }

    pub const fn config(&self) -> &ForecastConfig {
        &self.config
    }

    /// Fit Holt damped-trend over dense/sparse `HourlySpendPoint` history and project `horizon_hours` forward.
    pub fn forecast(
        &self,
        series: &[HourlySpendPoint],
        horizon_hours: usize,
        remaining_budget_nano_usd: Option<u64>,
    ) -> SpendForecastReport {
        let horizon = horizon_hours.max(1);
        if series.is_empty() {
            return SpendForecastReport {
                observed_hours: 0,
                horizon_hours: horizon,
                current_level_nano_usd_per_hr: 0.0,
                current_trend_nano_usd_per_hr2: 0.0,
                projected_additional_nano_usd: 0,
                lower_95_additional_nano_usd: 0,
                upper_95_additional_nano_usd: 0,
                hourly_projections_nano_usd: vec![0; horizon],
                estimated_hours_to_exhaustion: remaining_budget_nano_usd
                    .filter(|&b| b == 0)
                    .map(|_| 0.0),
                estimated_exhaustion_unix_nano: None,
            };
        }

        // Densify sparse hourly points across `[min_bucket..=max_bucket]` (capped at last 720 hours = 30 days)
        let mut sorted = series.to_vec();
        sorted.sort_by_key(|p| p.hour_bucket);
        let last_bucket = sorted.last().map(|p| p.hour_bucket).unwrap_or(0);
        let first_bucket = sorted
            .first()
            .map(|p| p.hour_bucket)
            .unwrap_or(0)
            .max(last_bucket.saturating_sub(719));

        let dense_len = usize::try_from(last_bucket - first_bucket + 1).unwrap_or(1);
        let mut dense = vec![0.0f64; dense_len];
        for pt in &sorted {
            if pt.hour_bucket >= first_bucket && pt.hour_bucket <= last_bucket {
                let idx = (pt.hour_bucket - first_bucket) as usize;
                dense[idx] += pt.total_nano_usd as f64;
            }
        }

        let diurnal_factors = if self.config.use_diurnal_seasonality && dense.len() >= 48 {
            compute_diurnal_factors(&dense, first_bucket)
        } else {
            [1.0f64; 24]
        };

        // De-seasonalize observations before fitting Holt linear level + damped trend
        let deseasonalized: Vec<f64> = dense
            .iter()
            .enumerate()
            .map(|(i, &val)| {
                let hod = ((first_bucket + i as u64) % 24) as usize;
                let factor = diurnal_factors[hod].max(0.15);
                val / factor
            })
            .collect();

        let alpha = self.config.level_alpha.clamp(0.01, 1.0);
        let beta = self.config.trend_beta.clamp(0.01, 1.0);
        let phi = self.config.trend_damping_phi.clamp(0.50, 1.0);

        let mut level = deseasonalized[0];
        let mut trend = if deseasonalized.len() >= 2 {
            deseasonalized[1] - deseasonalized[0]
        } else {
            0.0
        };

        let mut sq_err_sum = 0.0f64;
        for &obs in deseasonalized.iter().skip(1) {
            let one_step_pred = (level + phi * trend).max(0.0);
            let err = obs - one_step_pred;
            sq_err_sum += err * err;

            let prev_level = level;
            level = alpha * obs + (1.0 - alpha) * (prev_level + phi * trend);
            trend = beta * (level - prev_level) + (1.0 - beta) * phi * trend;
        }

        let rmse = if deseasonalized.len() > 2 {
            (sq_err_sum / ((deseasonalized.len() - 1) as f64)).sqrt()
        } else {
            level * 0.25
        };

        let mut hourly_projections = Vec::with_capacity(horizon);
        let mut cumulative_proj = 0.0f64;
        let mut damped_sum = 0.0f64;
        let mut phi_pow = 1.0f64;
        let mut exhaustion_hours: Option<f64> =
            remaining_budget_nano_usd.filter(|&b| b == 0).map(|_| 0.0);

        for step in 1..=horizon {
            phi_pow *= phi;
            damped_sum += phi_pow;
            let base_pred = (level + damped_sum * trend).max(0.0);
            let future_bucket = last_bucket + (step as u64);
            let hod = (future_bucket % 24) as usize;
            let seasonal_pred = (base_pred * diurnal_factors[hod]).max(0.0);

            let prev_cum = cumulative_proj;
            cumulative_proj += seasonal_pred;
            hourly_projections.push(seasonal_pred.round() as u64);

            if exhaustion_hours.is_none()
                && let Some(rem) = remaining_budget_nano_usd
                && cumulative_proj >= (rem as f64)
            {
                let needed = (rem as f64 - prev_cum).max(0.0);
                let frac = if seasonal_pred > 0.0 {
                    (needed / seasonal_pred).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                exhaustion_hours = Some(((step - 1) as f64) + frac);
            }
        }

        // 95% prediction interval widens with `sqrt(horizon)`
        let margin_95 = 1.96 * rmse * (horizon as f64).sqrt();
        let proj_u64 = cumulative_proj.round().max(0.0) as u64;
        let lower_95 = (cumulative_proj - margin_95).round().max(0.0) as u64;
        let upper_95 = (cumulative_proj + margin_95).round().max(0.0) as u64;

        let last_end_ns = last_bucket.saturating_add(1).saturating_mul(NS_PER_HOUR);
        let exhaustion_ns = exhaustion_hours.map(|hrs| {
            let add_ns = (hrs * (NS_PER_HOUR as f64)).round().max(0.0) as u64;
            last_end_ns.saturating_add(add_ns)
        });

        SpendForecastReport {
            observed_hours: dense.len(),
            horizon_hours: horizon,
            current_level_nano_usd_per_hr: level.max(0.0),
            current_trend_nano_usd_per_hr2: trend,
            projected_additional_nano_usd: proj_u64,
            lower_95_additional_nano_usd: lower_95,
            upper_95_additional_nano_usd: upper_95,
            hourly_projections_nano_usd: hourly_projections,
            estimated_hours_to_exhaustion: exhaustion_hours,
            estimated_exhaustion_unix_nano: exhaustion_ns,
        }
    }
}

fn compute_diurnal_factors(dense: &[f64], first_bucket: u64) -> [f64; 24] {
    let overall_mean = dense.iter().sum::<f64>() / (dense.len() as f64);
    if overall_mean <= 0.0 {
        return [1.0; 24];
    }
    let mut sums = [0.0f64; 24];
    let mut counts = [0u64; 24];
    for (idx, &val) in dense.iter().enumerate() {
        let hod = ((first_bucket + idx as u64) % 24) as usize;
        sums[hod] += val;
        counts[hod] += 1;
    }
    let mut factors = [1.0f64; 24];
    for h in 0..24 {
        if counts[h] > 0 {
            let raw = (sums[h] / (counts[h] as f64)) / overall_mean;
            // Shrink slightly toward 1.0 to avoid extreme zero/spike overfitting
            factors[h] = (0.75 * raw + 0.25).clamp(0.15, 4.0);
        }
    }
    factors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holt_forecaster_projects_growing_spend_and_budget_exhaustion_time() {
        let forecaster = FinOpsCostForecaster::default();
        // 24 hours ramping linearly from $0.10/hr to $0.33/hr
        let points: Vec<HourlySpendPoint> = (0..24u64)
            .map(|h| HourlySpendPoint {
                hour_bucket: 1000 + h,
                hour_start_unix_nano: (1000 + h) * NS_PER_HOUR,
                call_count: 10,
                total_tokens: 50_000,
                total_nano_usd: (100_000_000 + h * 10_000_000),
                net_cache_savings_nano_usd: 0,
            })
            .collect();

        // Remaining budget $1.00 (1_000_000_000 nano-USD) at ~$0.34/hr -> exhausts in ~2.8-3.2 hours
        let report = forecaster.forecast(&points, 24, Some(1_000_000_000));
        assert_eq!(report.observed_hours, 24);
        assert!(report.current_trend_nano_usd_per_hr2 > 0.0);
        let hrs = report
            .estimated_hours_to_exhaustion
            .expect("exhaustion predicted within 24h");
        assert!(hrs > 1.5 && hrs < 5.0);
        assert!(report.upper_95_additional_nano_usd >= report.projected_additional_nano_usd);
    }
}
