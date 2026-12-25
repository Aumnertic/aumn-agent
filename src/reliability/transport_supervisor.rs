//! MCP & Service HTTP/UDS Transport Supervisor.
//!
//! Supervises stateful child-process (`stdio`) and network (`StreamableHttp`, UDS + loopback/HTTPS
//! dual-path) transports with:
//! - Single-flight reconnect coalescing (preventing concurrent tool calls from spawning duplicate
//!   MCP server processes when a transport drops);
//! - Automatic UDS-to-HTTP failover when a stale Unix domain socket refuses connections, with
//!   periodic background UDS recovery probing;
//! - Exponentially Weighted Moving Average (EWMA) latency & error-rate health scoring;
//! - Per-endpoint Circuit Breaker integration so dead endpoints fail fast without stalling turns.

use std::collections::HashMap;
use std::future::Future;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

use super::circuit_breaker::{CircuitBreaker, CircuitBreakerConfig, CircuitState};
use super::{HealthGrade, ReliabilityClock, default_clock};

/// Active transport route selected for a dual-path local service (`aumn-hub` / `aumn-cal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointRoute {
    UnixSocket,
    HttpPrimary,
    HttpFallbackFromStaleUds,
}

/// Lifecycle phase of a supervised MCP or service transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportPhase {
    Healthy,
    Suspect,
    Reconnecting,
    CooldownOpen,
}

/// Configuration for [`TransportSupervisor`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransportSupervisorConfig {
    /// EWMA smoothing factor `alpha` in `(0.0, 1.0]` for latency and error-rate tracking.
    pub ewma_alpha: f64,
    /// Latency threshold above which a transport is graded [`HealthGrade::Degraded`].
    pub degraded_latency: Duration,
    /// Duration to stick to HTTP fallback after a stale/refused Unix socket error before
    /// re-probing the UDS socket file.
    pub uds_reprobe_interval: Duration,
    /// Circuit breaker configuration applied to discovery/handshake attempts per endpoint.
    pub handshake_breaker: CircuitBreakerConfig,
}

impl Default for TransportSupervisorConfig {
    fn default() -> Self {
        Self {
            ewma_alpha: 0.25,
            degraded_latency: Duration::from_secs(4),
            uds_reprobe_interval: Duration::from_secs(30),
            handshake_breaker: CircuitBreakerConfig {
                minimum_calls: 2,
                failure_rate_threshold: 0.50,
                consecutive_failure_threshold: 2,
                base_open_timeout: Duration::from_secs(10),
                max_open_timeout: Duration::from_secs(120),
                open_escalation_factor: 2.0,
                half_open_permitted_calls: 1,
                half_open_success_threshold: 1,
                ..CircuitBreakerConfig::default()
            },
        }
    }
}

/// Point-in-time health & routing telemetry for a supervised endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EndpointHealthSnapshot {
    pub endpoint: String,
    pub phase: TransportPhase,
    pub grade: HealthGrade,
    pub preferred_route: EndpointRoute,
    pub ewma_latency_ms: f64,
    pub ewma_error_rate: f64,
    pub reconnect_generation: u64,
    pub total_calls: u64,
    pub total_transport_errors: u64,
    pub total_protocol_errors: u64,
    pub total_uds_fallbacks: u64,
    pub circuit_state: CircuitState,
    pub remaining_cooldown_ms: u64,
    pub last_error: Option<String>,
}

#[derive(Debug)]
struct EndpointState {
    phase: TransportPhase,
    ewma_latency_ms: f64,
    ewma_error_rate: f64,
    has_samples: bool,
    reconnect_generation: u64,
    uds_sticky_fallback_until_ms: u64,
    total_calls: u64,
    total_transport_errors: u64,
    total_protocol_errors: u64,
    total_uds_fallbacks: u64,
    last_error: Option<String>,
}

impl Default for EndpointState {
    fn default() -> Self {
        Self {
            phase: TransportPhase::Healthy,
            ewma_latency_ms: 0.0,
            ewma_error_rate: 0.0,
            has_samples: false,
            reconnect_generation: 0,
            uds_sticky_fallback_until_ms: 0,
            total_calls: 0,
            total_transport_errors: 0,
            total_protocol_errors: 0,
            total_uds_fallbacks: 0,
            last_error: None,
        }
    }
}

#[derive(Debug)]
struct ManagedEndpoint {
    name: String,
    breaker: CircuitBreaker,
    reconnect_lock: AsyncMutex<()>,
    state: Mutex<EndpointState>,
}

/// Returns `true` if `err` represents a stale or unreachable Unix Domain Socket (`ENOENT`,
/// `ECONNREFUSED`, `ENOTSOCK`, `ECONNRESET`) where falling back to the configured loopback/HTTPS
/// endpoint is safe BEFORE any request bytes were processed by the peer.
pub fn is_stale_uds_connect_error(err: &anyhow::Error) -> bool {
    for io_err in err
        .chain()
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
    {
        if matches!(
            io_err.kind(),
            ErrorKind::ConnectionRefused
                | ErrorKind::NotFound
                | ErrorKind::AddrNotAvailable
                | ErrorKind::ConnectionAborted
        ) {
            return true;
        }
    }
    let msg = format!("{err:#}").to_ascii_lowercase();
    msg.contains("failed to connect uds")
        && (msg.contains("connection refused") || msg.contains("no such file"))
}

/// Distinguishes transport/pipe/connection drops (which require reconnecting the MCP session)
/// from application/tool validation errors (where the underlying connection remains healthy).
pub fn is_transport_disconnect_error(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.contains("transport closed")
        || lower.contains("transport send")
        || lower.contains("broken pipe")
        || lower.contains("connection reset")
        || lower.contains("eof while") && lower.contains("transport")
        || lower.contains("channel closed")
        || lower.contains("child process exited")
}

/// Multi-endpoint transport supervisor managing MCP servers and dual-path UDS/HTTP service clients.
#[derive(Clone, Debug)]
pub struct TransportSupervisor {
    cfg: TransportSupervisorConfig,
    clock: Arc<dyn ReliabilityClock>,
    endpoints: Arc<Mutex<HashMap<String, Arc<ManagedEndpoint>>>>,
}

impl Default for TransportSupervisor {
    fn default() -> Self {
        Self::new(TransportSupervisorConfig::default())
    }
}

impl TransportSupervisor {
    pub fn new(cfg: TransportSupervisorConfig) -> Self {
        Self::with_clock(cfg, default_clock())
    }

    pub fn with_clock(
        cfg: TransportSupervisorConfig,
        clock: Arc<dyn ReliabilityClock>,
    ) -> Self {
        let sanitized = TransportSupervisorConfig {
            ewma_alpha: cfg.ewma_alpha.clamp(0.01, 1.0),
            degraded_latency: cfg.degraded_latency.max(Duration::from_millis(50)),
            uds_reprobe_interval: cfg.uds_reprobe_interval.max(Duration::from_secs(1)),
            handshake_breaker: cfg.handshake_breaker.sanitized(),
        };
        Self {
            cfg: sanitized,
            clock,
            endpoints: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn endpoint(&self, name: &str) -> Arc<ManagedEndpoint> {
        let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(found) = map.get(name) {
            return Arc::clone(found);
        }
        let created = Arc::new(ManagedEndpoint {
            name: name.to_owned(),
            breaker: CircuitBreaker::with_clock(
                format!("transport:{name}"),
                self.cfg.handshake_breaker.clone(),
                Arc::clone(&self.clock),
            ),
            reconnect_lock: AsyncMutex::new(()),
            state: Mutex::new(EndpointState::default()),
        });
        map.insert(name.to_owned(), Arc::clone(&created));
        created
    }

    /// Returns `Err(remaining_cooldown)` if the endpoint's handshake circuit breaker is currently
    /// open so callers (e.g. `McpManager::discover_server`) can skip dead servers instantaneously
    /// instead of blocking every turn for `connect_timeout`!
    pub fn check_handshake_allowed(&self, endpoint: &str) -> Result<(), Duration> {
        let ep = self.endpoint(endpoint);
        let snap = ep.breaker.snapshot();
        match snap.state {
            CircuitState::Open | CircuitState::ForcedOpen => {
                Err(Duration::from_millis(snap.remaining_cooldown_ms.max(1)))
            }
            _ => Ok(()),
        }
    }

    /// Coalesces concurrent reconnect/discovery attempts for `endpoint`: while one task is running
    /// `connect_fn`, concurrent callers await the per-endpoint `reconnect_lock` and reuse a cached
    /// connection via `fast_check()` if the leader succeeded!
    pub async fn run_single_flight_handshake<T, E, FastCheck, ConnectFn, Fut>(
        &self,
        endpoint: &str,
        mut fast_check: FastCheck,
        connect_fn: ConnectFn,
    ) -> Result<T, TransportHandshakeError<E>>
    where
        FastCheck: FnMut() -> Option<T>,
        ConnectFn: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, E>>,
        E: std::fmt::Display,
    {
        if let Some(ready) = fast_check() {
            return Ok(ready);
        }
        let ep = self.endpoint(endpoint);
        let _guard = ep.reconnect_lock.lock().await;
        if let Some(ready) = fast_check() {
            return Ok(ready);
        }

        let permit = ep.breaker.try_acquire().map_err(|rej| {
            let wait_ms = rej.retry_after().map_or(1_000, |d| d.as_millis() as u64);
            let mut st = ep.state.lock().unwrap_or_else(|e| e.into_inner());
            st.phase = TransportPhase::CooldownOpen;
            TransportHandshakeError::CooldownOpen {
                endpoint: endpoint.to_owned(),
                retry_after_ms: wait_ms,
            }
        })?;

        {
            let mut st = ep.state.lock().unwrap_or_else(|e| e.into_inner());
            st.phase = TransportPhase::Reconnecting;
        }

        let start_ms = self.clock.monotonic_ms();
        match connect_fn().await {
            Ok(connected) => {
                let elapsed_ms = self.clock.monotonic_ms().saturating_sub(start_ms);
                permit.record_success();
                let mut st = ep.state.lock().unwrap_or_else(|e| e.into_inner());
                st.phase = TransportPhase::Healthy;
                st.reconnect_generation = st.reconnect_generation.saturating_add(1);
                st.last_error = None;
                st.has_samples = false;
                self.observe_ewma_locked(&mut st, elapsed_ms as f64, false);
                Ok(connected)
            }
            Err(err) => {
                let elapsed_ms = self.clock.monotonic_ms().saturating_sub(start_ms);
                let msg = err.to_string();
                permit.record_failure();
                let cb_state = ep.breaker.state();
                let mut st = ep.state.lock().unwrap_or_else(|e| e.into_inner());
                st.total_transport_errors += 1;
                st.last_error = Some(msg);
                st.phase = if matches!(cb_state, CircuitState::Open | CircuitState::ForcedOpen) {
                    TransportPhase::CooldownOpen
                } else {
                    TransportPhase::Suspect
                };
                self.observe_ewma_locked(&mut st, elapsed_ms as f64, true);
                Err(TransportHandshakeError::Failed(err))
            }
        }
    }

    /// Selects the active route (`UnixSocket` vs `HttpPrimary` vs `HttpFallbackFromStaleUds`)
    /// for a dual-path service client.
    pub fn select_dual_path_route(
        &self,
        endpoint: &str,
        uds_path: Option<&Path>,
    ) -> EndpointRoute {
        let Some(sock) = uds_path else {
            return EndpointRoute::HttpPrimary;
        };
        if !sock.exists() {
            return EndpointRoute::HttpFallbackFromStaleUds;
        }
        let ep = self.endpoint(endpoint);
        let now_ms = self.clock.monotonic_ms();
        let st = ep.state.lock().unwrap_or_else(|e| e.into_inner());
        if now_ms < st.uds_sticky_fallback_until_ms {
            EndpointRoute::HttpFallbackFromStaleUds
        } else {
            EndpointRoute::UnixSocket
        }
    }

    /// Records a stale UDS connect failure and activates sticky HTTP fallback for
    /// `uds_reprobe_interval` so subsequent requests don't pay repeated failed UDS connect syscalls.
    pub fn mark_uds_connect_failed(&self, endpoint: &str, reason: &str) {
        let ep = self.endpoint(endpoint);
        let now_ms = self.clock.monotonic_ms();
        let reprobe_ms = u64::try_from(self.cfg.uds_reprobe_interval.as_millis()).unwrap_or(30_000);
        let mut st = ep.state.lock().unwrap_or_else(|e| e.into_inner());
        st.uds_sticky_fallback_until_ms = now_ms.saturating_add(reprobe_ms);
        st.total_uds_fallbacks += 1;
        st.last_error = Some(reason.to_owned());
    }

    /// Records completion of an operational RPC/HTTP/MCP tool call on `endpoint`.
    pub fn record_call_outcome(
        &self,
        endpoint: &str,
        duration: Duration,
        error_text: Option<&str>,
    ) {
        let ep = self.endpoint(endpoint);
        let dur_ms = duration.as_secs_f64() * 1000.0;
        let mut st = ep.state.lock().unwrap_or_else(|e| e.into_inner());
        st.total_calls += 1;
        match error_text {
            None => {
                if st.phase == TransportPhase::Suspect {
                    st.phase = TransportPhase::Healthy;
                }
                self.observe_ewma_locked(&mut st, dur_ms, false);
            }
            Some(err) => {
                let is_transport = is_transport_disconnect_error(err);
                if is_transport {
                    st.total_transport_errors += 1;
                    st.phase = TransportPhase::Suspect;
                } else {
                    st.total_protocol_errors += 1;
                }
                st.last_error = Some(err.to_owned());
                self.observe_ewma_locked(&mut st, dur_ms, is_transport);
            }
        }
    }

    pub fn reset_endpoint(&self, endpoint: &str) {
        let ep = self.endpoint(endpoint);
        ep.breaker.reset();
        let mut st = ep.state.lock().unwrap_or_else(|e| e.into_inner());
        st.phase = TransportPhase::Healthy;
        st.uds_sticky_fallback_until_ms = 0;
        st.last_error = None;
    }

    pub fn snapshot(&self, endpoint: &str, uds_path: Option<&Path>) -> EndpointHealthSnapshot {
        let ep = self.endpoint(endpoint);
        let cb = ep.breaker.snapshot();
        let route = self.select_dual_path_route(endpoint, uds_path);
        let st = ep.state.lock().unwrap_or_else(|e| e.into_inner());
        let phase = match cb.state {
            CircuitState::Open | CircuitState::ForcedOpen => TransportPhase::CooldownOpen,
            _ if st.phase == TransportPhase::CooldownOpen => TransportPhase::Healthy,
            _ => st.phase,
        };
        let degraded_ms = self.cfg.degraded_latency.as_secs_f64() * 1000.0;
        let grade = if phase == TransportPhase::CooldownOpen {
            HealthGrade::Tripped
        } else if phase == TransportPhase::Suspect
            || st.ewma_error_rate >= 0.35
            || st.ewma_latency_ms >= degraded_ms
            || route == EndpointRoute::HttpFallbackFromStaleUds
        {
            HealthGrade::Degraded
        } else {
            HealthGrade::Healthy
        };
        EndpointHealthSnapshot {
            endpoint: ep.name.clone(),
            phase,
            grade,
            preferred_route: route,
            ewma_latency_ms: st.ewma_latency_ms,
            ewma_error_rate: st.ewma_error_rate,
            reconnect_generation: st.reconnect_generation,
            total_calls: st.total_calls,
            total_transport_errors: st.total_transport_errors,
            total_protocol_errors: st.total_protocol_errors,
            total_uds_fallbacks: st.total_uds_fallbacks,
            circuit_state: cb.state,
            remaining_cooldown_ms: cb.remaining_cooldown_ms,
            last_error: st.last_error.clone(),
        }
    }

    pub fn all_snapshots(&self) -> Vec<EndpointHealthSnapshot> {
        let names: Vec<String> = self
            .endpoints
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect();
        let mut out: Vec<_> = names
            .into_iter()
            .map(|name| self.snapshot(&name, None))
            .collect();
        out.sort_by(|a, b| a.endpoint.cmp(&b.endpoint));
        out
    }

    fn observe_ewma_locked(&self, st: &mut EndpointState, latency_ms: f64, failed: bool) {
        let err_sample = if failed { 1.0 } else { 0.0 };
        if !st.has_samples {
            st.ewma_latency_ms = latency_ms;
            st.ewma_error_rate = err_sample;
            st.has_samples = true;
        } else {
            let a = self.cfg.ewma_alpha;
            st.ewma_latency_ms = a * latency_ms + (1.0 - a) * st.ewma_latency_ms;
            st.ewma_error_rate = a * err_sample + (1.0 - a) * st.ewma_error_rate;
        }
    }
}

/// Error returned by [`TransportSupervisor::run_single_flight_handshake`].
#[derive(Debug, thiserror::Error)]
pub enum TransportHandshakeError<E> {
    #[error("transport `{endpoint}` is in failure cooldown (retry after {retry_after_ms}ms)")]
    CooldownOpen {
        endpoint: String,
        retry_after_ms: u64,
    },
    #[error(transparent)]
    Failed(E),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reliability::ManualClock;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn coalesces_single_flight_handshakes_trips_cooldown_and_recovers_uds_route() {
        let clock = Arc::new(ManualClock::new(1_766_660_000_000));
        let sup = TransportSupervisor::with_clock(
            TransportSupervisorConfig {
                uds_reprobe_interval: Duration::from_secs(20),
                ..TransportSupervisorConfig::default()
            },
            clock.clone(),
        );

        // Two consecutive handshake failures trip CooldownOpen so the 3rd fails instantaneously!
        for _ in 0..2 {
            let res = sup
                .run_single_flight_handshake("dead-mcp", || None, || async {
                    Err::<(), _>("spawn ENOENT")
                })
                .await;
            assert!(matches!(res, Err(TransportHandshakeError::Failed(_))));
        }
        assert!(sup.check_handshake_allowed("dead-mcp").is_err());
        let third = sup
            .run_single_flight_handshake("dead-mcp", || None, || async { Ok::<_, &str>(()) })
            .await;
        assert!(matches!(
            third,
            Err(TransportHandshakeError::CooldownOpen { .. })
        ));

        // Advance past 10s cooldown -> HalfOpen probe succeeds -> Healthy!
        clock.advance(Duration::from_secs(11));
        let connects = AtomicUsize::new(0);
        let ok = sup
            .run_single_flight_handshake(
                "dead-mcp",
                || None,
                || async {
                    connects.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, &str>("conn-v1")
                },
            )
            .await
            .unwrap();
        assert_eq!(ok, "conn-v1");
        assert_eq!(connects.load(Ordering::SeqCst), 1);
        assert_eq!(sup.snapshot("dead-mcp", None).grade, HealthGrade::Healthy);

        // Stale UDS socket switches to sticky HTTP fallback, then re-probes UDS after interval.
        let tmp = tempfile::tempdir().unwrap();
        let fake_sock = tmp.path().join("hub.sock");
        std::fs::write(&fake_sock, b"").unwrap();
        assert_eq!(
            sup.select_dual_path_route("aumn-hub", Some(&fake_sock)),
            EndpointRoute::UnixSocket
        );
        sup.mark_uds_connect_failed("aumn-hub", "ECONNREFUSED on stale hub.sock");
        assert_eq!(
            sup.select_dual_path_route("aumn-hub", Some(&fake_sock)),
            EndpointRoute::HttpFallbackFromStaleUds
        );
        clock.advance(Duration::from_secs(25));
        assert_eq!(
            sup.select_dual_path_route("aumn-hub", Some(&fake_sock)),
            EndpointRoute::UnixSocket
        );
    }
}
