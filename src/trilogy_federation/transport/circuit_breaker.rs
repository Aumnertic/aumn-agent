//! Per-Service 3-State Adaptive Circuit Breaker, EWMA / Percentile Latency Health Monitor,
//! and Automatic Unix-Domain-Socket -> HTTP Fallback Lane Switcher.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use super::trace::TrilogyServiceId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportLane {
    UnixSocket,
    HttpLoopbackOrTls,
    SseStream,
}

impl TransportLane {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnixSocket => "uds",
            Self::HttpLoopbackOrTls => "http",
            Self::SseStream => "sse",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CircuitState {
    Closed,
    Open,
    HalfOpen,
}

impl CircuitState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Open => "open",
            Self::HalfOpen => "half_open",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallOutcomeKind {
    Success { latency_ms: u64 },
    DomainRejection { status_code: u16, latency_ms: u64 },
    RateLimited { retry_after_ms: Option<u64> },
    TransientFailure { reason: String },
}

impl CallOutcomeKind {
    pub fn from_http_status(status_code: u16, latency_ms: u64, retry_after_ms: Option<u64>) -> Self {
        match status_code {
            200..=299 => Self::Success { latency_ms },
            429 => Self::RateLimited { retry_after_ms },
            408 | 500..=599 => Self::TransientFailure { reason: format!("HTTP {status_code}") },
            _ => Self::DomainRejection { status_code, latency_ms },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CircuitBreakerConfig {
    pub consecutive_failure_threshold: u32,
    pub rolling_window_min_calls: usize,
    pub rolling_window_size: usize,
    pub failure_rate_threshold: f64,
    pub open_cooldown_ms: i64,
    pub max_open_cooldown_ms: i64,
    pub half_open_success_threshold: u32,
    pub half_open_max_in_flight: u32,
    pub latency_ewma_alpha: f64,
    pub uds_recovery_probe_interval_ms: i64,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            consecutive_failure_threshold: 4,
            rolling_window_min_calls: 8,
            rolling_window_size: 32,
            failure_rate_threshold: 0.55,
            open_cooldown_ms: 5_000,
            max_open_cooldown_ms: 60_000,
            half_open_success_threshold: 2,
            half_open_max_in_flight: 1,
            latency_ewma_alpha: 0.25,
            uds_recovery_probe_interval_ms: 15_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CircuitAdmission {
    Admitted { state: CircuitState, is_half_open_probe: bool },
    Rejected { retry_at_ms: i64, reason: String },
}

impl CircuitAdmission {
    pub const fn is_admitted(&self) -> bool {
        matches!(self, Self::Admitted { .. })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaneHealthSnapshot {
    pub peer: TrilogyServiceId,
    pub lane: TransportLane,
    pub state: CircuitState,
    pub consecutive_failures: u32,
    pub consecutive_half_open_successes: u32,
    pub rolling_failure_rate: f64,
    pub ewma_latency_ms: f64,
    pub p50_latency_ms: u64,
    pub p95_latency_ms: u64,
    pub total_successes: u64,
    pub total_transient_failures: u64,
    pub total_domain_rejections: u64,
    pub total_short_circuited: u64,
    pub open_until_ms: Option<i64>,
    pub last_error: Option<String>,
    pub last_transition_at_ms: i64,
}

struct LaneState {
    state: CircuitState,
    consecutive_failures: u32,
    open_trips_streak: u32,
    half_open_successes: u32,
    half_open_in_flight: u32,
    open_until_ms: i64,
    rolling_outcomes: VecDeque<bool>,
    latency_samples_ms: VecDeque<u64>,
    ewma_latency_ms: Option<f64>,
    total_successes: u64,
    total_transient_failures: u64,
    total_domain_rejections: u64,
    total_short_circuited: u64,
    last_error: Option<String>,
    last_transition_at_ms: i64,
}

impl LaneState {
    fn new() -> Self {
        Self {
            state: CircuitState::Closed,
            consecutive_failures: 0,
            open_trips_streak: 0,
            half_open_successes: 0,
            half_open_in_flight: 0,
            open_until_ms: 0,
            rolling_outcomes: VecDeque::with_capacity(64),
            latency_samples_ms: VecDeque::with_capacity(128),
            ewma_latency_ms: None,
            total_successes: 0,
            total_transient_failures: 0,
            total_domain_rejections: 0,
            total_short_circuited: 0,
            last_error: None,
            last_transition_at_ms: 0,
        }
    }

    fn record_latency(&mut self, latency_ms: u64, alpha: f64) {
        if self.latency_samples_ms.len() >= 128 {
            self.latency_samples_ms.pop_front();
        }
        self.latency_samples_ms.push_back(latency_ms);
        let s = latency_ms as f64;
        self.ewma_latency_ms = Some(self.ewma_latency_ms.map_or(s, |prev| alpha * s + (1.0 - alpha) * prev));
    }

    fn push_rolling(&mut self, ok: bool, cap: usize) {
        if self.rolling_outcomes.len() >= cap.max(4) {
            self.rolling_outcomes.pop_front();
        }
        self.rolling_outcomes.push_back(ok);
    }

    fn rolling_failure_rate(&self) -> f64 {
        if self.rolling_outcomes.is_empty() {
            return 0.0;
        }
        let fails = self.rolling_outcomes.iter().filter(|&&ok| !ok).count();
        fails as f64 / self.rolling_outcomes.len() as f64
    }

    fn percentiles(&self) -> (u64, u64) {
        if self.latency_samples_ms.is_empty() {
            return (0, 0);
        }
        let mut sorted: Vec<u64> = self.latency_samples_ms.iter().copied().collect();
        sorted.sort_unstable();
        let n = sorted.len() - 1;
        (sorted[(n * 50) / 100], sorted[(n * 95) / 100])
    }
}

pub struct FederationCircuitMatrix {
    cfg: CircuitBreakerConfig,
    lanes: Mutex<BTreeMap<(TrilogyServiceId, TransportLane), LaneState>>,
    last_uds_probe_ms: Mutex<BTreeMap<TrilogyServiceId, i64>>,
}

impl Default for FederationCircuitMatrix {
    fn default() -> Self {
        Self::new(CircuitBreakerConfig::default())
    }
}

impl FederationCircuitMatrix {
    pub fn new(cfg: CircuitBreakerConfig) -> Self {
        Self { cfg, lanes: Mutex::new(BTreeMap::new()), last_uds_probe_ms: Mutex::new(BTreeMap::new()) }
    }

    pub fn config(&self) -> &CircuitBreakerConfig { &self.cfg }

    pub fn check_admission(&self, peer: TrilogyServiceId, lane: TransportLane, now_ms: i64) -> CircuitAdmission {
        let mut guard = self.lanes.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry((peer, lane)).or_insert_with(LaneState::new);
        match entry.state {
            CircuitState::Closed => CircuitAdmission::Admitted { state: CircuitState::Closed, is_half_open_probe: false },
            CircuitState::Open => {
                if now_ms >= entry.open_until_ms {
                    entry.state = CircuitState::HalfOpen;
                    entry.half_open_successes = 0;
                    entry.half_open_in_flight = 1;
                    entry.last_transition_at_ms = now_ms;
                    CircuitAdmission::Admitted { state: CircuitState::HalfOpen, is_half_open_probe: true }
                } else {
                    entry.total_short_circuited = entry.total_short_circuited.saturating_add(1);
                    CircuitAdmission::Rejected {
                        retry_at_ms: entry.open_until_ms,
                        reason: entry.last_error.clone().unwrap_or_else(|| "circuit breaker open".to_owned()),
                    }
                }
            }
            CircuitState::HalfOpen => {
                if entry.half_open_in_flight < self.cfg.half_open_max_in_flight.max(1) {
                    entry.half_open_in_flight += 1;
                    CircuitAdmission::Admitted { state: CircuitState::HalfOpen, is_half_open_probe: true }
                } else {
                    entry.total_short_circuited = entry.total_short_circuited.saturating_add(1);
                    CircuitAdmission::Rejected {
                        retry_at_ms: now_ms.saturating_add(500),
                        reason: "half-open probe already in flight".to_owned(),
                    }
                }
            }
        }
    }

    pub fn record_outcome(
        &self,
        peer: TrilogyServiceId,
        lane: TransportLane,
        outcome: CallOutcomeKind,
        is_half_open_probe: bool,
        now_ms: i64,
    ) -> Option<CircuitState> {
        let mut guard = self.lanes.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry((peer, lane)).or_insert_with(LaneState::new);
        let prev_state = entry.state;
        if is_half_open_probe && entry.half_open_in_flight > 0 {
            entry.half_open_in_flight -= 1;
        }
        let alpha = self.cfg.latency_ewma_alpha.clamp(0.01, 0.95);

        match outcome {
            CallOutcomeKind::Success { latency_ms } => {
                entry.total_successes = entry.total_successes.saturating_add(1);
                entry.consecutive_failures = 0;
                entry.record_latency(latency_ms, alpha);
                entry.push_rolling(true, self.cfg.rolling_window_size);
                if entry.state == CircuitState::HalfOpen {
                    entry.half_open_successes = entry.half_open_successes.saturating_add(1);
                    if entry.half_open_successes >= self.cfg.half_open_success_threshold.max(1) {
                        entry.state = CircuitState::Closed;
                        entry.open_trips_streak = 0;
                        entry.half_open_in_flight = 0;
                        entry.rolling_outcomes.clear();
                        entry.last_error = None;
                        entry.last_transition_at_ms = now_ms;
                    }
                }
            }
            CallOutcomeKind::DomainRejection { latency_ms, .. } => {
                entry.total_domain_rejections = entry.total_domain_rejections.saturating_add(1);
                entry.consecutive_failures = 0;
                entry.record_latency(latency_ms, alpha);
                entry.push_rolling(true, self.cfg.rolling_window_size);
            }
            CallOutcomeKind::RateLimited { retry_after_ms } => {
                entry.total_transient_failures = entry.total_transient_failures.saturating_add(1);
                entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
                entry.push_rolling(false, self.cfg.rolling_window_size);
                entry.last_error = Some("HTTP 429 rate limited".to_owned());
                let wait = retry_after_ms
                    .map(|v| v as i64)
                    .unwrap_or(self.cfg.open_cooldown_ms)
                    .clamp(500, self.cfg.max_open_cooldown_ms);
                Self::trip_open(entry, wait, now_ms);
            }
            CallOutcomeKind::TransientFailure { reason } => {
                entry.total_transient_failures = entry.total_transient_failures.saturating_add(1);
                entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
                entry.push_rolling(false, self.cfg.rolling_window_size);
                entry.last_error = Some(reason);

                let rate_tripped = entry.rolling_outcomes.len() >= self.cfg.rolling_window_min_calls.max(2)
                    && entry.rolling_failure_rate() >= self.cfg.failure_rate_threshold;
                let streak_tripped = entry.consecutive_failures >= self.cfg.consecutive_failure_threshold.max(1);
                if entry.state == CircuitState::HalfOpen || streak_tripped || rate_tripped {
                    entry.open_trips_streak = entry.open_trips_streak.saturating_add(1);
                    let shift = (entry.open_trips_streak.saturating_sub(1)).min(6);
                    let backoff = self.cfg.open_cooldown_ms.saturating_mul(1_i64 << shift).min(self.cfg.max_open_cooldown_ms);
                    Self::trip_open(entry, backoff, now_ms);
                }
            }
        }
        (entry.state != prev_state).then_some(entry.state)
    }

    fn trip_open(entry: &mut LaneState, cooldown_ms: i64, now_ms: i64) {
        entry.state = CircuitState::Open;
        entry.half_open_successes = 0;
        entry.half_open_in_flight = 0;
        entry.open_until_ms = now_ms.saturating_add(cooldown_ms.max(500));
        entry.last_transition_at_ms = now_ms;
    }

    pub fn select_best_rpc_lane(
        &self,
        peer: TrilogyServiceId,
        uds_path: Option<&Path>,
        http_configured: bool,
        now_ms: i64,
    ) -> std::result::Result<(TransportLane, bool), i64> {
        let mut earliest_retry: Option<i64> = None;
        if let Some(sock) = uds_path && sock.exists() {
            match self.check_admission(peer, TransportLane::UnixSocket, now_ms) {
                CircuitAdmission::Admitted { is_half_open_probe, .. } => {
                    self.last_uds_probe_ms.lock().unwrap_or_else(|e| e.into_inner()).insert(peer, now_ms);
                    return Ok((TransportLane::UnixSocket, is_half_open_probe));
                }
                CircuitAdmission::Rejected { retry_at_ms, .. } => {
                    let force_probe = {
                        let mut probes = self.last_uds_probe_ms.lock().unwrap_or_else(|e| e.into_inner());
                        let last = probes.get(&peer).copied().unwrap_or(0);
                        (now_ms.saturating_sub(last) >= self.cfg.uds_recovery_probe_interval_ms)
                            .then(|| probes.insert(peer, now_ms))
                            .is_some()
                    };
                    if force_probe {
                        return Ok((TransportLane::UnixSocket, true));
                    }
                    earliest_retry = Some(retry_at_ms);
                }
            }
        }
        if http_configured {
            match self.check_admission(peer, TransportLane::HttpLoopbackOrTls, now_ms) {
                CircuitAdmission::Admitted { is_half_open_probe, .. } => {
                    return Ok((TransportLane::HttpLoopbackOrTls, is_half_open_probe));
                }
                CircuitAdmission::Rejected { retry_at_ms, .. } => {
                    earliest_retry = Some(earliest_retry.map_or(retry_at_ms, |p| p.min(retry_at_ms)));
                }
            }
        }
        Err(earliest_retry.unwrap_or_else(|| now_ms.saturating_add(self.cfg.open_cooldown_ms)))
    }

    pub fn force_reset_peer(&self, peer: TrilogyServiceId, now_ms: i64) {
        let mut guard = self.lanes.lock().unwrap_or_else(|e| e.into_inner());
        for ((p, _), entry) in guard.iter_mut() {
            if *p == peer {
                entry.state = CircuitState::Closed;
                entry.consecutive_failures = 0;
                entry.open_trips_streak = 0;
                entry.half_open_successes = 0;
                entry.half_open_in_flight = 0;
                entry.open_until_ms = 0;
                entry.rolling_outcomes.clear();
                entry.last_error = None;
                entry.last_transition_at_ms = now_ms;
            }
        }
    }

    pub fn snapshots(&self) -> Vec<LaneHealthSnapshot> {
        let guard = self.lanes.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .iter()
            .map(|(&(peer, lane), st)| {
                let (p50, p95) = st.percentiles();
                LaneHealthSnapshot {
                    peer,
                    lane,
                    state: st.state,
                    consecutive_failures: st.consecutive_failures,
                    consecutive_half_open_successes: st.half_open_successes,
                    rolling_failure_rate: st.rolling_failure_rate(),
                    ewma_latency_ms: st.ewma_latency_ms.unwrap_or(0.0),
                    p50_latency_ms: p50,
                    p95_latency_ms: p95,
                    total_successes: st.total_successes,
                    total_transient_failures: st.total_transient_failures,
                    total_domain_rejections: st.total_domain_rejections,
                    total_short_circuited: st.total_short_circuited,
                    open_until_ms: (st.state == CircuitState::Open).then_some(st.open_until_ms),
                    last_error: st.last_error.clone(),
                    last_transition_at_ms: st.last_transition_at_ms,
                }
            })
            .collect()
    }

    pub fn is_peer_healthy(&self, peer: TrilogyServiceId, now_ms: i64) -> bool {
        let guard = self.lanes.lock().unwrap_or_else(|e| e.into_inner());
        let mut saw_any = false;
        for (&(p, _), st) in guard.iter() {
            if p == peer {
                saw_any = true;
                if st.state != CircuitState::Open || now_ms >= st.open_until_ms {
                    return true;
                }
            }
        }
        !saw_any
    }
}
