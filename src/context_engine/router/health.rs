//! Time-Decayed EWMA Latency, TTFT & Error-Rate Health Tracker with Three-State Circuit Breakers.
//!
//! Tracks real-time operational health per [`super::catalog::ModelEndpoint`] using continuous
//! half-life EWMA smoothing (`alpha = 1 - exp(-dt / half_life_ms)`), sliding empirical latency
//! quantiles (`P50`, `P95`, `P99`), `Retry-After` cooldowns, and `Closed` / `Open` / `HalfOpen`
//! circuit breakers.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

/// Circuit breaker state governing endpoint admission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CircuitState {
    Closed,
    Open {
        opened_at_ms: u64,
        reopen_at_ms: u64,
        reason: String,
    },
    HalfOpen {
        remaining_probe_permits: usize,
        consecutive_probe_successes: usize,
    },
}

/// Configuration parameters for EWMA smoothing and circuit-breaker trip thresholds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HealthTrackerConfig {
    /// Time decay half-life in milliseconds for EWMA latency and error rates.
    pub ewma_half_life_ms: f64,
    /// Maximum recent TTFT samples retained in the ring buffer for P50/P95/P99 calculation.
    pub quantile_window_samples: usize,
    /// Minimum observations before error-rate EWMA can trip the circuit breaker.
    pub min_samples_before_trip: u64,
    /// EWMA error rate `[0.0, 1.0]` above which the circuit opens.
    pub trip_error_rate_threshold: f64,
    /// Consecutive hard failures that immediately trip the circuit regardless of EWMA.
    pub consecutive_failures_trip: usize,
    /// Default open-circuit cooldown window in milliseconds when no `Retry-After` header is provided.
    pub default_open_cooldown_ms: u64,
    /// Number of consecutive probe successes in `HalfOpen` required to close the circuit.
    pub half_open_required_successes: usize,
}

impl Default for HealthTrackerConfig {
    fn default() -> Self {
        Self {
            ewma_half_life_ms: 45_000.0,
            quantile_window_samples: 64,
            min_samples_before_trip: 4,
            trip_error_rate_threshold: 0.42,
            consecutive_failures_trip: 3,
            default_open_cooldown_ms: 20_000,
            half_open_required_successes: 2,
        }
    }
}

/// Single observed call outcome recorded against an endpoint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallTelemetrySample {
    pub timestamp_ms: u64,
    pub succeeded: bool,
    pub is_rate_limit_429: bool,
    pub is_timeout: bool,
    pub ttft_ms: Option<f64>,
    pub total_latency_ms: f64,
    pub output_tokens: usize,
    pub retry_after_ms: Option<u64>,
    pub error_label: Option<String>,
}

/// Point-in-time health snapshot queried by [`super::scoring::CandidateScorer`] and hedging logic.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EndpointHealthSnapshot {
    pub endpoint_id: String,
    pub observations: u64,
    pub ewma_ttft_ms: f64,
    pub ewma_total_latency_ms: f64,
    pub ewma_tokens_per_sec: f64,
    pub ewma_error_rate: f64,
    pub ewma_rate_limit_rate: f64,
    pub p50_ttft_ms: f64,
    pub p95_ttft_ms: f64,
    pub p99_ttft_ms: f64,
    pub consecutive_failures: usize,
    pub circuit: CircuitState,
    pub admiteable_now: bool,
}

#[derive(Debug, Clone)]
struct EndpointState {
    observations: u64,
    last_update_ms: u64,
    ewma_ttft_ms: f64,
    ewma_total_latency_ms: f64,
    ewma_tokens_per_sec: f64,
    ewma_error_rate: f64,
    ewma_rate_limit_rate: f64,
    ttft_ring: VecDeque<f64>,
    consecutive_failures: usize,
    circuit: CircuitState,
}

impl EndpointState {
    fn new(baseline_ttft_ms: f64, baseline_tps: f64) -> Self {
        Self {
            observations: 0,
            last_update_ms: 0,
            ewma_ttft_ms: baseline_ttft_ms,
            ewma_total_latency_ms: baseline_ttft_ms * 2.5,
            ewma_tokens_per_sec: baseline_tps,
            ewma_error_rate: 0.0,
            ewma_rate_limit_rate: 0.0,
            ttft_ring: VecDeque::new(),
            consecutive_failures: 0,
            circuit: CircuitState::Closed,
        }
    }
}

/// Multi-endpoint health & circuit-breaker registry.
#[derive(Debug, Clone, Default)]
pub struct EndpointHealthRegistry {
    config: HealthTrackerConfig,
    states: BTreeMap<String, EndpointState>,
}

impl EndpointHealthRegistry {
    /// Creates a new registry with the specified configuration.
    pub fn new(config: HealthTrackerConfig) -> Self {
        Self {
            config,
            states: BTreeMap::new(),
        }
    }

    /// Checks whether `endpoint_id` is currently eligible to receive routed traffic at `now_ms`,
    /// transitioning expired `Open` circuits into `HalfOpen`.
    pub fn check_admissible(&mut self, endpoint_id: &str, now_ms: u64) -> bool {
        let Some(st) = self.states.get_mut(endpoint_id) else {
            return true;
        };
        match st.circuit {
            CircuitState::Closed => true,
            CircuitState::Open { reopen_at_ms, .. } => {
                if now_ms >= reopen_at_ms {
                    st.circuit = CircuitState::HalfOpen {
                        remaining_probe_permits: self.config.half_open_required_successes,
                        consecutive_probe_successes: 0,
                    };
                    true
                } else {
                    false
                }
            }
            CircuitState::HalfOpen {
                ref mut remaining_probe_permits,
                ..
            } => {
                if *remaining_probe_permits > 0 {
                    *remaining_probe_permits -= 1;
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Records a completed or failed call sample and updates EWMA metrics + circuit breaker state.
    pub fn record_sample(
        &mut self,
        endpoint_id: &str,
        baseline_ttft_ms: f64,
        baseline_tps: f64,
        sample: &CallTelemetrySample,
    ) {
        let st = self
            .states
            .entry(endpoint_id.to_owned())
            .or_insert_with(|| EndpointState::new(baseline_ttft_ms, baseline_tps));

        let alpha = if st.observations == 0 || sample.timestamp_ms <= st.last_update_ms {
            0.25
        } else {
            let dt = (sample.timestamp_ms - st.last_update_ms) as f64;
            let hl = self.config.ewma_half_life_ms.max(1_000.0);
            (1.0 - (-std::f64::consts::LN_2 * dt / hl).exp()).clamp(0.10, 0.85)
        };

        st.observations += 1;
        st.last_update_ms = st.last_update_ms.max(sample.timestamp_ms);

        let err_val = if sample.succeeded { 0.0 } else { 1.0 };
        let rl_val = if sample.is_rate_limit_429 { 1.0 } else { 0.0 };
        st.ewma_error_rate = (1.0 - alpha) * st.ewma_error_rate + alpha * err_val;
        st.ewma_rate_limit_rate = (1.0 - alpha) * st.ewma_rate_limit_rate + alpha * rl_val;

        if let Some(ttft) = sample.ttft_ms {
            let clamped_ttft = ttft.max(1.0);
            st.ewma_ttft_ms = (1.0 - alpha) * st.ewma_ttft_ms + alpha * clamped_ttft;
            if st.ttft_ring.len() >= self.config.quantile_window_samples.max(8) {
                st.ttft_ring.pop_front();
            }
            st.ttft_ring.push_back(clamped_ttft);
        }

        if sample.succeeded {
            st.ewma_total_latency_ms =
                (1.0 - alpha) * st.ewma_total_latency_ms + alpha * sample.total_latency_ms.max(1.0);
            if sample.output_tokens > 0 && sample.total_latency_ms > 10.0 {
                let gen_ms = (sample.total_latency_ms - sample.ttft_ms.unwrap_or(0.0)).max(15.0);
                let obs_tps = (sample.output_tokens as f64) / (gen_ms / 1_000.0);
                st.ewma_tokens_per_sec =
                    (1.0 - alpha) * st.ewma_tokens_per_sec + alpha * obs_tps.clamp(1.0, 2_000.0);
            }
            st.consecutive_failures = 0;

            if let CircuitState::HalfOpen {
                consecutive_probe_successes,
                remaining_probe_permits,
            } = st.circuit
            {
                let next_succ = consecutive_probe_successes + 1;
                if next_succ >= self.config.half_open_required_successes {
                    st.circuit = CircuitState::Closed;
                    st.ewma_error_rate *= 0.5;
                } else {
                    st.circuit = CircuitState::HalfOpen {
                        remaining_probe_permits: remaining_probe_permits.max(1),
                        consecutive_probe_successes: next_succ,
                    };
                }
            }
        } else {
            st.consecutive_failures += 1;
            let cooldown = sample
                .retry_after_ms
                .unwrap_or(self.config.default_open_cooldown_ms)
                .max(1_000);

            let should_trip = matches!(st.circuit, CircuitState::HalfOpen { .. })
                || sample.retry_after_ms.is_some()
                || st.consecutive_failures >= self.config.consecutive_failures_trip
                || (st.observations >= self.config.min_samples_before_trip
                    && st.ewma_error_rate >= self.config.trip_error_rate_threshold);

            if should_trip {
                st.circuit = CircuitState::Open {
                    opened_at_ms: sample.timestamp_ms,
                    reopen_at_ms: sample.timestamp_ms.saturating_add(cooldown),
                    reason: sample
                        .error_label
                        .clone()
                        .unwrap_or_else(|| "error_threshold_exceeded".to_owned()),
                };
            }
        }
    }

    /// Reads an immutable [`EndpointHealthSnapshot`] for `endpoint_id` at `now_ms`.
    pub fn snapshot(
        &self,
        endpoint_id: &str,
        baseline_ttft_ms: f64,
        baseline_tps: f64,
        now_ms: u64,
    ) -> EndpointHealthSnapshot {
        let Some(st) = self.states.get(endpoint_id) else {
            return EndpointHealthSnapshot {
                endpoint_id: endpoint_id.to_owned(),
                observations: 0,
                ewma_ttft_ms: baseline_ttft_ms,
                ewma_total_latency_ms: baseline_ttft_ms * 2.5,
                ewma_tokens_per_sec: baseline_tps,
                ewma_error_rate: 0.0,
                ewma_rate_limit_rate: 0.0,
                p50_ttft_ms: baseline_ttft_ms,
                p95_ttft_ms: baseline_ttft_ms * 1.45,
                p99_ttft_ms: baseline_ttft_ms * 1.85,
                consecutive_failures: 0,
                circuit: CircuitState::Closed,
                admiteable_now: true,
            };
        };

        let (p50, p95, p99) = if st.ttft_ring.is_empty() {
            (
                st.ewma_ttft_ms,
                st.ewma_ttft_ms * 1.45,
                st.ewma_ttft_ms * 1.85,
            )
        } else {
            let mut sorted: Vec<f64> = st.ttft_ring.iter().copied().collect();
            sorted.sort_by(f64::total_cmp);
            (
                empirical_quantile(&sorted, 0.50),
                empirical_quantile(&sorted, 0.95),
                empirical_quantile(&sorted, 0.99),
            )
        };

        let admiteable_now = match st.circuit {
            CircuitState::Closed => true,
            CircuitState::Open { reopen_at_ms, .. } => now_ms >= reopen_at_ms,
            CircuitState::HalfOpen {
                remaining_probe_permits,
                ..
            } => remaining_probe_permits > 0,
        };

        EndpointHealthSnapshot {
            endpoint_id: endpoint_id.to_owned(),
            observations: st.observations,
            ewma_ttft_ms: st.ewma_ttft_ms,
            ewma_total_latency_ms: st.ewma_total_latency_ms,
            ewma_tokens_per_sec: st.ewma_tokens_per_sec,
            ewma_error_rate: st.ewma_error_rate,
            ewma_rate_limit_rate: st.ewma_rate_limit_rate,
            p50_ttft_ms: p50,
            p95_ttft_ms: p95,
            p99_ttft_ms: p99,
            consecutive_failures: st.consecutive_failures,
            circuit: st.circuit.clone(),
            admiteable_now,
        }
    }
}

fn empirical_quantile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let pos = ((sorted.len() - 1) as f64 * q.clamp(0.0, 1.0)).round() as usize;
    sorted[pos.min(sorted.len() - 1)]
}
