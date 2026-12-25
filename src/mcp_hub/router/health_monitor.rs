//! Upstream MCP Health Supervisor: EWMA + p50/p95/p99 latency tracking,
//! three-state circuit breaker (`Closed -> Open -> HalfOpen`), periodic ping
//! sweeps, and schema/capability drift alerts.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};

use serde::{Deserialize, Serialize};

use crate::mcp_hub::protocol::{JsonRpcError, now_epoch_ms};
use crate::mcp_hub::router::upstream_pool::UpstreamSupervisorPool;

/// Tuning parameters for per-server circuit breaking and health scoring.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthPolicyConfig {
    pub failure_threshold: u32,
    pub half_open_cooldown_ms: i64,
    pub half_open_successes_to_close: u32,
    pub ewma_alpha: f64,
    pub latency_window_samples: usize,
    pub degraded_latency_ms: f64,
}

impl Default for HealthPolicyConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 4,
            half_open_cooldown_ms: 10_000,
            half_open_successes_to_close: 2,
            ewma_alpha: 0.25,
            latency_window_samples: 128,
            degraded_latency_ms: 2_500.0,
        }
    }
}

/// Three-state resilience circuit breaker status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CircuitBreakerStatus {
    Closed,
    Open {
        opened_at_ms: i64,
        retry_after_ms: i64,
    },
    HalfOpen {
        consecutive_probe_successes: u32,
        probe_in_flight: bool,
    },
}

/// Rolling EWMA and exact-window percentile latency tracker.
#[derive(Debug, Clone)]
pub struct LatencyWindow {
    alpha: f64,
    ewma_ms: Option<f64>,
    ewma_variance: f64,
    samples: VecDeque<u64>,
    capacity: usize,
    min_ms: Option<u64>,
    max_ms: Option<u64>,
}

impl LatencyWindow {
    pub fn new(alpha: f64, capacity: usize) -> Self {
        Self {
            alpha: alpha.clamp(0.01, 0.99),
            ewma_ms: None,
            ewma_variance: 0.0,
            samples: VecDeque::with_capacity(capacity.max(8)),
            capacity: capacity.max(8),
            min_ms: None,
            max_ms: None,
        }
    }

    pub fn observe(&mut self, sample_ms: u64) {
        let x = sample_ms as f64;
        match self.ewma_ms {
            None => {
                self.ewma_ms = Some(x);
                self.ewma_variance = 0.0;
            }
            Some(prev) => {
                let diff = x - prev;
                let incr = self.alpha * diff;
                self.ewma_ms = Some(prev + incr);
                self.ewma_variance = (1.0 - self.alpha) * (self.ewma_variance + diff * incr);
            }
        }
        self.min_ms = Some(self.min_ms.map_or(sample_ms, |m| m.min(sample_ms)));
        self.max_ms = Some(self.max_ms.map_or(sample_ms, |m| m.max(sample_ms)));

        if self.samples.len() >= self.capacity {
            self.samples.pop_front();
        }
        self.samples.push_back(sample_ms);
    }

    pub fn ewma_ms(&self) -> Option<f64> {
        self.ewma_ms
    }

    pub fn stddev_ms(&self) -> f64 {
        self.ewma_variance.max(0.0).sqrt()
    }

    pub fn percentile(&self, quantile: f64) -> Option<u64> {
        if self.samples.is_empty() {
            return None;
        }
        let mut sorted: Vec<u64> = self.samples.iter().copied().collect();
        sorted.sort_unstable();
        let q = quantile.clamp(0.0, 1.0);
        let idx = ((sorted.len() - 1) as f64 * q).round() as usize;
        sorted.get(idx).copied()
    }
}

#[derive(Debug, Clone)]
struct ServerHealthEntry {
    circuit: CircuitBreakerStatus,
    latency: LatencyWindow,
    consecutive_failures: u32,
    total_successes: u64,
    total_failures: u64,
    circuit_trip_count: u64,
    last_error: Option<String>,
    last_ping_rtt_ms: Option<u64>,
    last_checked_at_ms: Option<i64>,
    last_schema_digest: Option<String>,
    schema_drift_events: u64,
}

impl ServerHealthEntry {
    fn new(cfg: &HealthPolicyConfig) -> Self {
        Self {
            circuit: CircuitBreakerStatus::Closed,
            latency: LatencyWindow::new(cfg.ewma_alpha, cfg.latency_window_samples),
            consecutive_failures: 0,
            total_successes: 0,
            total_failures: 0,
            circuit_trip_count: 0,
            last_error: None,
            last_ping_rtt_ms: None,
            last_checked_at_ms: None,
            last_schema_digest: None,
            schema_drift_events: 0,
        }
    }

    fn compute_health_score(&self, degraded_latency_ms: f64) -> f64 {
        match self.circuit {
            CircuitBreakerStatus::Open { .. } => return 0.0,
            CircuitBreakerStatus::HalfOpen { .. } => return 0.35,
            CircuitBreakerStatus::Closed => {}
        }
        let total = self.total_successes + self.total_failures;
        let reliability = if total == 0 {
            1.0
        } else {
            (self.total_successes as f64) / (total as f64)
        };
        let latency_penalty = match self.latency.ewma_ms() {
            Some(ms) if ms > degraded_latency_ms => {
                ((ms - degraded_latency_ms) / (degraded_latency_ms * 2.0)).clamp(0.0, 0.5)
            }
            _ => 0.0,
        };
        (reliability - latency_penalty).clamp(0.0, 1.0)
    }
}

/// Public telemetry report for a monitored upstream MCP server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerHealthSnapshot {
    pub server_id: String,
    pub circuit: CircuitBreakerStatus,
    pub health_score: f64,
    pub ewma_latency_ms: Option<f64>,
    pub p50_latency_ms: Option<u64>,
    pub p95_latency_ms: Option<u64>,
    pub p99_latency_ms: Option<u64>,
    pub consecutive_failures: u32,
    pub total_successes: u64,
    pub total_failures: u64,
    pub circuit_trip_count: u64,
    pub last_ping_rtt_ms: Option<u64>,
    pub last_error: Option<String>,
    pub schema_drift_events: u64,
}

/// Thread-safe health & circuit-breaker supervisor across all upstream MCP servers.
#[derive(Clone, Debug)]
pub struct UpstreamHealthMonitor {
    cfg: HealthPolicyConfig,
    entries: Arc<StdMutex<BTreeMap<String, ServerHealthEntry>>>,
}

impl Default for UpstreamHealthMonitor {
    fn default() -> Self {
        Self::new(HealthPolicyConfig::default())
    }
}

impl UpstreamHealthMonitor {
    pub fn new(cfg: HealthPolicyConfig) -> Self {
        Self {
            cfg,
            entries: Arc::new(StdMutex::new(BTreeMap::new())),
        }
    }

    pub fn policy(&self) -> &HealthPolicyConfig {
        &self.cfg
    }

    /// Evaluates the circuit-breaker gate before dispatching an upstream call.
    /// Transitions `Open -> HalfOpen` once `half_open_cooldown_ms` elapses and
    /// admits a single trial probe at a time.
    pub fn admit_call(&self, server_id: &str) -> Result<(), JsonRpcError> {
        let now = now_epoch_ms();
        let mut guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard
            .entry(server_id.to_owned())
            .or_insert_with(|| ServerHealthEntry::new(&self.cfg));

        match entry.circuit {
            CircuitBreakerStatus::Closed => Ok(()),
            CircuitBreakerStatus::Open {
                opened_at_ms,
                retry_after_ms,
            } => {
                if (now - opened_at_ms) >= retry_after_ms {
                    entry.circuit = CircuitBreakerStatus::HalfOpen {
                        consecutive_probe_successes: 0,
                        probe_in_flight: true,
                    };
                    Ok(())
                } else {
                    let remaining = retry_after_ms.saturating_sub(now - opened_at_ms);
                    Err(JsonRpcError::rate_limited(format!(
                        "circuit breaker OPEN for upstream `{server_id}` (retry in {remaining} ms)"
                    )))
                }
            }
            CircuitBreakerStatus::HalfOpen {
                consecutive_probe_successes,
                probe_in_flight,
            } => {
                if probe_in_flight {
                    Err(JsonRpcError::rate_limited(format!(
                        "circuit breaker HALF-OPEN probe already in flight for `{server_id}`"
                    )))
                } else {
                    entry.circuit = CircuitBreakerStatus::HalfOpen {
                        consecutive_probe_successes,
                        probe_in_flight: true,
                    };
                    Ok(())
                }
            }
        }
    }

    /// Records a successful call duration, closing a `HalfOpen` circuit once
    /// `half_open_successes_to_close` consecutive probes pass.
    pub fn record_success(&self, server_id: &str, duration_ms: u64) {
        let now = now_epoch_ms();
        let mut guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard
            .entry(server_id.to_owned())
            .or_insert_with(|| ServerHealthEntry::new(&self.cfg));
        entry.latency.observe(duration_ms);
        entry.consecutive_failures = 0;
        entry.total_successes += 1;
        entry.last_checked_at_ms = Some(now);
        entry.last_error = None;

        if let CircuitBreakerStatus::HalfOpen {
            consecutive_probe_successes,
            ..
        } = entry.circuit
        {
            let next = consecutive_probe_successes + 1;
            if next >= self.cfg.half_open_successes_to_close.max(1) {
                entry.circuit = CircuitBreakerStatus::Closed;
            } else {
                entry.circuit = CircuitBreakerStatus::HalfOpen {
                    consecutive_probe_successes: next,
                    probe_in_flight: false,
                };
            }
        }
    }

    /// Records an upstream transport or timeout failure, tripping the circuit
    /// breaker to `Open` when `failure_threshold` is reached (or immediately
    /// when a `HalfOpen` trial probe fails).
    pub fn record_failure(&self, server_id: &str, reason: impl Into<String>) {
        let now = now_epoch_ms();
        let mut guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard
            .entry(server_id.to_owned())
            .or_insert_with(|| ServerHealthEntry::new(&self.cfg));
        entry.consecutive_failures += 1;
        entry.total_failures += 1;
        entry.last_checked_at_ms = Some(now);
        entry.last_error = Some(reason.into());

        let should_trip = matches!(entry.circuit, CircuitBreakerStatus::HalfOpen { .. })
            || entry.consecutive_failures >= self.cfg.failure_threshold.max(1);
        if should_trip && !matches!(entry.circuit, CircuitBreakerStatus::Open { .. }) {
            entry.circuit_trip_count += 1;
            entry.circuit = CircuitBreakerStatus::Open {
                opened_at_ms: now,
                retry_after_ms: self.cfg.half_open_cooldown_ms.max(100),
            };
        } else if matches!(entry.circuit, CircuitBreakerStatus::Open { .. }) {
            // Refresh open timestamp if failed again during half-open transition:
            entry.circuit = CircuitBreakerStatus::Open {
                opened_at_ms: now,
                retry_after_ms: self.cfg.half_open_cooldown_ms.max(100),
            };
        }
    }

    /// Records a schema catalog SHA-256 fingerprint for `server_id` and returns
    /// `true` if the server's advertised schema drifted since its previous sync.
    pub fn observe_schema_digest(&self, server_id: &str, digest_hex: &str) -> bool {
        let mut guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard
            .entry(server_id.to_owned())
            .or_insert_with(|| ServerHealthEntry::new(&self.cfg));
        let drifted = entry
            .last_schema_digest
            .as_deref()
            .is_some_and(|prev| prev != digest_hex);
        if drifted {
            entry.schema_drift_events += 1;
        }
        entry.last_schema_digest = Some(digest_hex.to_owned());
        drifted
    }

    /// Executes an active `ping` sweep across all servers in `pool`, updating
    /// RTT metrics and circuit-breaker states.
    pub async fn run_ping_sweep(
        &self,
        pool: &UpstreamSupervisorPool,
    ) -> Vec<ServerHealthSnapshot> {
        for server_id in pool.server_ids() {
            if self.admit_call(&server_id).is_err() {
                continue;
            }
            match pool.ping_server(&server_id).await {
                Ok(rtt_ms) => {
                    self.record_success(&server_id, rtt_ms);
                    let mut guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
                    if let Some(entry) = guard.get_mut(&server_id) {
                        entry.last_ping_rtt_ms = Some(rtt_ms);
                    }
                }
                Err(err) => {
                    self.record_failure(&server_id, err.message);
                }
            }
        }
        self.snapshots()
    }

    pub fn snapshot_for(&self, server_id: &str) -> Option<ServerHealthSnapshot> {
        let guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard.get(server_id)?;
        Some(self.build_snapshot(server_id, entry))
    }

    pub fn snapshots(&self) -> Vec<ServerHealthSnapshot> {
        let guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        let mut list: Vec<ServerHealthSnapshot> = guard
            .iter()
            .map(|(id, entry)| self.build_snapshot(id, entry))
            .collect();
        list.sort_by(|a, b| {
            b.health_score
                .partial_cmp(&a.health_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.server_id.cmp(&b.server_id))
        });
        list
    }

    fn build_snapshot(&self, server_id: &str, entry: &ServerHealthEntry) -> ServerHealthSnapshot {
        ServerHealthSnapshot {
            server_id: server_id.to_owned(),
            circuit: entry.circuit,
            health_score: entry.compute_health_score(self.cfg.degraded_latency_ms),
            ewma_latency_ms: entry.latency.ewma_ms(),
            p50_latency_ms: entry.latency.percentile(0.50),
            p95_latency_ms: entry.latency.percentile(0.95),
            p99_latency_ms: entry.latency.percentile(0.99),
            consecutive_failures: entry.consecutive_failures,
            total_successes: entry.total_successes,
            total_failures: entry.total_failures,
            circuit_trip_count: entry.circuit_trip_count,
            last_ping_rtt_ms: entry.last_ping_rtt_ms,
            last_error: entry.last_error.clone(),
            schema_drift_events: entry.schema_drift_events,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn circuit_breaker_trips_recovers_through_half_open_and_tracks_percentiles() {
        let monitor = UpstreamHealthMonitor::new(HealthPolicyConfig {
            failure_threshold: 2,
            half_open_cooldown_ms: 100,
            half_open_successes_to_close: 2,
            ..HealthPolicyConfig::default()
        });

        monitor.record_success("srv", 15);
        monitor.record_success("srv", 45);
        monitor.record_failure("srv", "broken pipe");
        assert!(monitor.admit_call("srv").is_ok());
        monitor.record_failure("srv", "timeout");
        assert!(monitor.admit_call("srv").is_err());

        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        // First probe admitted in HalfOpen; concurrent second probe rejected:
        assert!(monitor.admit_call("srv").is_ok());
        assert!(monitor.admit_call("srv").is_err());

        monitor.record_success("srv", 20);
        assert!(monitor.admit_call("srv").is_ok());
        monitor.record_success("srv", 18);

        let snap = monitor.snapshot_for("srv").unwrap();
        assert_eq!(snap.circuit, CircuitBreakerStatus::Closed);
        assert!(snap.p95_latency_ms.unwrap() >= 20);
    }
}
