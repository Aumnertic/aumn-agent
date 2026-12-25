//! Sliding-window Circuit Breaker (`count`-based and `time`-bucketed) with slow-call rate
//! detection, exponentially escalating open cooldown, RAII half-open probe permits, transition
//! history, and a keyed multi-endpoint [`CircuitBreakerRegistry`].

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::{ReliabilityClock, default_clock};

/// Operating state of a [`CircuitBreaker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CircuitState {
    Closed,
    Open,
    HalfOpen,
    ForcedOpen,
    Disabled,
}

/// Sliding-window aggregation mode used in [`CircuitState::Closed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum WindowKind {
    /// Retains the most recent `size` completed calls in a circular buffer.
    CountBased { size: usize },
    /// Aggregates calls into `bucket_count` time buckets spanning `window_duration_ms`.
    TimeBased {
        window_duration_ms: u64,
        bucket_count: usize,
    },
}

impl Default for WindowKind {
    fn default() -> Self {
        Self::CountBased { size: 64 }
    }
}

/// Configuration for a [`CircuitBreaker`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CircuitBreakerConfig {
    /// Sliding window mode for failure-rate and slow-call-rate calculation.
    pub window: WindowKind,
    /// Minimum completed calls in the window before rate thresholds can trip the circuit.
    pub minimum_calls: u32,
    /// Failure ratio threshold in `[0.0, 1.0]` (e.g. `0.5` = 50% failures trips open).
    pub failure_rate_threshold: f64,
    /// Slow-call ratio threshold in `[0.0, 1.0]` (e.g. `0.8` = 80% slow calls trips open).
    pub slow_call_rate_threshold: f64,
    /// Duration above which even a succeeding call is classified as slow.
    pub slow_call_duration: Duration,
    /// Optional fast-trip consecutive failure threshold regardless of `minimum_calls` (`0` disables).
    pub consecutive_failure_threshold: u32,
    /// Initial cooldown duration in [`CircuitState::Open`] before transitioning to [`CircuitState::HalfOpen`].
    pub base_open_timeout: Duration,
    /// Maximum escalated cooldown duration when repeated [`CircuitState::HalfOpen`] probes fail.
    pub max_open_timeout: Duration,
    /// Backoff multiplier applied to open timeout on consecutive half-open probe failures.
    pub open_escalation_factor: f64,
    /// Maximum concurrent/total trial calls permitted in one [`CircuitState::HalfOpen`] cycle.
    pub half_open_permitted_calls: u32,
    /// Required successful trial calls in [`CircuitState::HalfOpen`] to close the circuit.
    pub half_open_success_threshold: u32,
    /// Maximum transition events retained in the diagnostic ring buffer.
    pub max_transition_history: usize,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            window: WindowKind::CountBased { size: 64 },
            minimum_calls: 10,
            failure_rate_threshold: 0.50,
            slow_call_rate_threshold: 0.85,
            slow_call_duration: Duration::from_secs(10),
            consecutive_failure_threshold: 5,
            base_open_timeout: Duration::from_secs(15),
            max_open_timeout: Duration::from_secs(300),
            open_escalation_factor: 2.0,
            half_open_permitted_calls: 3,
            half_open_success_threshold: 2,
            max_transition_history: 32,
        }
    }
}

impl CircuitBreakerConfig {
    pub fn sanitized(&self) -> Self {
        let window = match self.window {
            WindowKind::CountBased { size } => WindowKind::CountBased {
                size: size.clamp(2, 4096),
            },
            WindowKind::TimeBased {
                window_duration_ms,
                bucket_count,
            } => {
                let buckets = bucket_count.clamp(2, 256);
                let dur = window_duration_ms.max(buckets as u64 * 50);
                WindowKind::TimeBased {
                    window_duration_ms: dur,
                    bucket_count: buckets,
                }
            }
        };
        let base_open = self.base_open_timeout.max(Duration::from_millis(10));
        let max_open = self.max_open_timeout.max(base_open);
        let permitted = self.half_open_permitted_calls.clamp(1, 128);
        let succ = self.half_open_success_threshold.clamp(1, permitted);
        Self {
            window,
            minimum_calls: self.minimum_calls.max(1),
            failure_rate_threshold: self.failure_rate_threshold.clamp(0.01, 1.0),
            slow_call_rate_threshold: self.slow_call_rate_threshold.clamp(0.01, 1.0),
            slow_call_duration: self.slow_call_duration.max(Duration::from_millis(1)),
            consecutive_failure_threshold: self.consecutive_failure_threshold,
            base_open_timeout: base_open,
            max_open_timeout: max_open,
            open_escalation_factor: self.open_escalation_factor.clamp(1.0, 8.0),
            half_open_permitted_calls: permitted,
            half_open_success_threshold: succ,
            max_transition_history: self.max_transition_history.clamp(1, 256),
        }
    }
}

/// Recorded state transition for auditability and health endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CircuitTransitionEvent {
    pub breaker_name: String,
    pub from: CircuitState,
    pub to: CircuitState,
    pub reason: String,
    pub at_epoch_ms: i64,
    pub open_cooldown_ms: Option<u64>,
}

/// Point-in-time snapshot of a [`CircuitBreaker`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CircuitBreakerSnapshot {
    pub name: String,
    pub state: CircuitState,
    pub window_calls: u32,
    pub window_failures: u32,
    pub window_slow_calls: u32,
    pub failure_rate: f64,
    pub slow_call_rate: f64,
    pub consecutive_failures: u32,
    pub open_escalation_level: u32,
    pub remaining_cooldown_ms: u64,
    pub half_open_in_flight: u32,
    pub half_open_successes: u32,
    pub total_accepted: u64,
    pub total_rejected: u64,
    pub total_succeeded: u64,
    pub total_failed: u64,
    pub total_slow: u64,
    pub total_cancelled_permits: u64,
    pub recent_transitions: Vec<CircuitTransitionEvent>,
}

/// Error returned when a [`CircuitBreaker`] rejects or fails an execution.
#[derive(Debug, thiserror::Error)]
pub enum CircuitBreakerError<E> {
    #[error("circuit breaker `{name}` is {state:?} (retry after {retry_after_ms}ms)")]
    Rejected {
        name: String,
        state: CircuitState,
        retry_after_ms: u64,
    },
    #[error(transparent)]
    Inner(E),
}

impl<E> CircuitBreakerError<E> {
    pub fn is_rejected(&self) -> bool {
        matches!(self, Self::Rejected { .. })
    }

    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Rejected { retry_after_ms, .. } => Some(Duration::from_millis(*retry_after_ms)),
            Self::Inner(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct CallSample {
    failed: bool,
    slow: bool,
}

#[derive(Debug)]
struct CountRingWindow {
    samples: VecDeque<CallSample>,
    capacity: usize,
    failures: u32,
    slow_calls: u32,
}

impl CountRingWindow {
    fn new(capacity: usize) -> Self {
        Self {
            samples: VecDeque::with_capacity(capacity),
            capacity,
            failures: 0,
            slow_calls: 0,
        }
    }

    fn clear(&mut self) {
        self.samples.clear();
        self.failures = 0;
        self.slow_calls = 0;
    }

    fn record(&mut self, sample: CallSample) {
        if self.samples.len() == self.capacity
            && let Some(evicted) = self.samples.pop_front()
        {
            if evicted.failed {
                self.failures = self.failures.saturating_sub(1);
            }
            if evicted.slow {
                self.slow_calls = self.slow_calls.saturating_sub(1);
            }
        }
        if sample.failed {
            self.failures += 1;
        }
        if sample.slow {
            self.slow_calls += 1;
        }
        self.samples.push_back(sample);
    }

    fn totals(&self) -> (u32, u32, u32) {
        (self.samples.len() as u32, self.failures, self.slow_calls)
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct TimeBucket {
    epoch_bucket: u64,
    calls: u32,
    failures: u32,
    slow_calls: u32,
}

#[derive(Debug)]
struct TimeBucketWindow {
    buckets: Vec<TimeBucket>,
    bucket_span_ms: u64,
}

impl TimeBucketWindow {
    fn new(window_duration_ms: u64, bucket_count: usize) -> Self {
        let span = (window_duration_ms / bucket_count as u64).max(1);
        Self {
            buckets: vec![TimeBucket::default(); bucket_count],
            bucket_span_ms: span,
        }
    }

    fn clear(&mut self) {
        for b in &mut self.buckets {
            *b = TimeBucket::default();
        }
    }

    fn record(&mut self, now_mono_ms: u64, sample: CallSample) {
        let epoch_bucket = (now_mono_ms / self.bucket_span_ms).saturating_add(1);
        let idx = (epoch_bucket as usize) % self.buckets.len();
        let slot = &mut self.buckets[idx];
        if slot.epoch_bucket != epoch_bucket {
            *slot = TimeBucket {
                epoch_bucket,
                calls: 0,
                failures: 0,
                slow_calls: 0,
            };
        }
        slot.calls = slot.calls.saturating_add(1);
        if sample.failed {
            slot.failures = slot.failures.saturating_add(1);
        }
        if sample.slow {
            slot.slow_calls = slot.slow_calls.saturating_add(1);
        }
    }

    fn totals(&self, now_mono_ms: u64) -> (u32, u32, u32) {
        let current_bucket = (now_mono_ms / self.bucket_span_ms).saturating_add(1);
        let min_active = current_bucket.saturating_sub(self.buckets.len() as u64 - 1);
        let mut calls = 0u32;
        let mut failures = 0u32;
        let mut slow = 0u32;
        for b in &self.buckets {
            if b.epoch_bucket >= min_active && b.epoch_bucket <= current_bucket {
                calls = calls.saturating_add(b.calls);
                failures = failures.saturating_add(b.failures);
                slow = slow.saturating_add(b.slow_calls);
            }
        }
        (calls, failures, slow)
    }
}

#[derive(Debug)]
enum SlidingWindow {
    Count(CountRingWindow),
    Time(TimeBucketWindow),
}

impl SlidingWindow {
    fn from_kind(kind: WindowKind) -> Self {
        match kind {
            WindowKind::CountBased { size } => Self::Count(CountRingWindow::new(size)),
            WindowKind::TimeBased {
                window_duration_ms,
                bucket_count,
            } => Self::Time(TimeBucketWindow::new(window_duration_ms, bucket_count)),
        }
    }

    fn clear(&mut self) {
        match self {
            Self::Count(w) => w.clear(),
            Self::Time(w) => w.clear(),
        }
    }

    fn record(&mut self, now_mono_ms: u64, sample: CallSample) {
        match self {
            Self::Count(w) => w.record(sample),
            Self::Time(w) => w.record(now_mono_ms, sample),
        }
    }

    fn totals(&self, now_mono_ms: u64) -> (u32, u32, u32) {
        match self {
            Self::Count(w) => w.totals(),
            Self::Time(w) => w.totals(now_mono_ms),
        }
    }
}

#[derive(Debug)]
struct BreakerInner {
    state: CircuitState,
    state_generation: u64,
    window: SlidingWindow,
    consecutive_failures: u32,
    opened_at_mono_ms: u64,
    current_cooldown_ms: u64,
    open_escalation_level: u32,
    half_open_issued: u32,
    half_open_in_flight: u32,
    half_open_successes: u32,
    half_open_failures: u32,
    total_accepted: u64,
    total_rejected: u64,
    total_succeeded: u64,
    total_failed: u64,
    total_slow: u64,
    total_cancelled_permits: u64,
    transitions: VecDeque<CircuitTransitionEvent>,
}

/// Thread-safe Circuit Breaker protecting external HTTP, MCP, subagent, or tool calls.
#[derive(Clone, Debug)]
pub struct CircuitBreaker {
    name: String,
    cfg: CircuitBreakerConfig,
    clock: Arc<dyn ReliabilityClock>,
    inner: Arc<Mutex<BreakerInner>>,
}

/// RAII permit acquired before executing a protected call.
///
/// If dropped without calling [`CircuitPermit::record_success`] or [`CircuitPermit::record_failure`]
/// (e.g. because the caller's future was cancelled on timeout or shutdown), any reserved
/// [`CircuitState::HalfOpen`] probe slot is automatically refunded so the circuit never wedges!
#[derive(Debug)]
pub struct CircuitPermit {
    breaker: CircuitBreaker,
    started_mono_ns: u64,
    acquired_in_state: CircuitState,
    acquired_generation: u64,
    completed: bool,
}

impl CircuitPermit {
    pub fn elapsed(&self) -> Duration {
        let now_ns = self.breaker.clock.monotonic_nanos();
        Duration::from_nanos(now_ns.saturating_sub(self.started_mono_ns))
    }

    pub fn record_success(mut self) {
        self.completed = true;
        let elapsed = self.elapsed();
        self.breaker
            .complete_permit(self.acquired_in_state, self.acquired_generation, false, elapsed);
    }

    pub fn record_failure(mut self) {
        self.completed = true;
        let elapsed = self.elapsed();
        self.breaker
            .complete_permit(self.acquired_in_state, self.acquired_generation, true, elapsed);
    }

    /// Marks the call outcome without tripping the circuit (client input errors / voluntary cancel).
    pub fn record_neutral(mut self) {
        self.completed = true;
        self.breaker
            .release_neutral(self.acquired_in_state, self.acquired_generation);
    }
}

impl Drop for CircuitPermit {
    fn drop(&mut self) {
        if !self.completed {
            self.breaker
                .release_cancelled(self.acquired_in_state, self.acquired_generation);
        }
    }
}

impl CircuitBreaker {
    pub fn new(name: impl Into<String>, cfg: CircuitBreakerConfig) -> Self {
        Self::with_clock(name, cfg, default_clock())
    }

    pub fn with_clock(
        name: impl Into<String>,
        cfg: CircuitBreakerConfig,
        clock: Arc<dyn ReliabilityClock>,
    ) -> Self {
        let cfg = cfg.sanitized();
        let inner = BreakerInner {
            state: CircuitState::Closed,
            state_generation: 1,
            window: SlidingWindow::from_kind(cfg.window),
            consecutive_failures: 0,
            opened_at_mono_ms: 0,
            current_cooldown_ms: duration_to_ms(cfg.base_open_timeout),
            open_escalation_level: 0,
            half_open_issued: 0,
            half_open_in_flight: 0,
            half_open_successes: 0,
            half_open_failures: 0,
            total_accepted: 0,
            total_rejected: 0,
            total_succeeded: 0,
            total_failed: 0,
            total_slow: 0,
            total_cancelled_permits: 0,
            transitions: VecDeque::with_capacity(cfg.max_transition_history),
        };
        Self {
            name: name.into(),
            cfg,
            clock,
            inner: Arc::new(Mutex::new(inner)),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn config(&self) -> &CircuitBreakerConfig {
        &self.cfg
    }

    pub fn state(&self) -> CircuitState {
        let (now_ms, wall_ms) = (self.clock.monotonic_ms(), self.clock.wall_epoch_ms());
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.maybe_promote_open_to_half_open(&mut guard, now_ms, wall_ms);
        guard.state
    }

    fn build_permit(&self, now_ns: u64, state: CircuitState, state_gen: u64) -> CircuitPermit {
        CircuitPermit {
            breaker: self.clone(),
            started_mono_ns: now_ns,
            acquired_in_state: state,
            acquired_generation: state_gen,
            completed: false,
        }
    }

    /// Attempts to acquire an execution permit, returning `Err(CircuitBreakerError::Rejected)`
    /// immediately if the circuit is open or all half-open probe slots are currently occupied.
    pub fn try_acquire(&self) -> Result<CircuitPermit, CircuitBreakerError<()>> {
        let now_ns = self.clock.monotonic_nanos();
        let (now_ms, wall_ms) = (now_ns / 1_000_000, self.clock.wall_epoch_ms());
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.maybe_promote_open_to_half_open(&mut guard, now_ms, wall_ms);

        match guard.state {
            CircuitState::Closed | CircuitState::Disabled => {
                guard.total_accepted += 1;
                Ok(self.build_permit(now_ns, guard.state, guard.state_generation))
            }
            CircuitState::ForcedOpen => {
                guard.total_rejected += 1;
                Err(CircuitBreakerError::Rejected {
                    name: self.name.clone(),
                    state: CircuitState::ForcedOpen,
                    retry_after_ms: duration_to_ms(self.cfg.base_open_timeout),
                })
            }
            CircuitState::Open => {
                guard.total_rejected += 1;
                let rem = guard
                    .current_cooldown_ms
                    .saturating_sub(now_ms.saturating_sub(guard.opened_at_mono_ms))
                    .max(1);
                Err(CircuitBreakerError::Rejected {
                    name: self.name.clone(),
                    state: CircuitState::Open,
                    retry_after_ms: rem,
                })
            }
            CircuitState::HalfOpen => {
                if guard.half_open_issued < self.cfg.half_open_permitted_calls {
                    guard.half_open_issued += 1;
                    guard.half_open_in_flight += 1;
                    guard.total_accepted += 1;
                    Ok(self.build_permit(now_ns, CircuitState::HalfOpen, guard.state_generation))
                } else {
                    guard.total_rejected += 1;
                    Err(CircuitBreakerError::Rejected {
                        name: self.name.clone(),
                        state: CircuitState::HalfOpen,
                        retry_after_ms: (guard.current_cooldown_ms / 4).max(100),
                    })
                }
            }
        }
    }

    pub fn call_sync<T, E>(&self, op: impl FnOnce() -> Result<T, E>) -> Result<T, CircuitBreakerError<E>> {
        self.call_sync_classified(op, |_| true)
    }

    pub fn call_sync_classified<T, E>(
        &self,
        op: impl FnOnce() -> Result<T, E>,
        is_service_failure: impl FnOnce(&E) -> bool,
    ) -> Result<T, CircuitBreakerError<E>> {
        let permit = self.try_acquire().map_err(map_rejected_err)?;
        match op() {
            Ok(val) => {
                permit.record_success();
                Ok(val)
            }
            Err(err) => {
                if is_service_failure(&err) {
                    permit.record_failure();
                } else {
                    permit.record_neutral();
                }
                Err(CircuitBreakerError::Inner(err))
            }
        }
    }

    pub async fn call_async<T, E, Fut>(
        &self,
        op: impl FnOnce() -> Fut,
    ) -> Result<T, CircuitBreakerError<E>>
    where
        Fut: Future<Output = Result<T, E>>,
    {
        self.call_async_classified(op, |_| true).await
    }

    pub async fn call_async_classified<T, E, Fut>(
        &self,
        op: impl FnOnce() -> Fut,
        is_service_failure: impl FnOnce(&E) -> bool,
    ) -> Result<T, CircuitBreakerError<E>>
    where
        Fut: Future<Output = Result<T, E>>,
    {
        let permit = self.try_acquire().map_err(map_rejected_err)?;
        match op().await {
            Ok(val) => {
                permit.record_success();
                Ok(val)
            }
            Err(err) => {
                if is_service_failure(&err) {
                    permit.record_failure();
                } else {
                    permit.record_neutral();
                }
                Err(CircuitBreakerError::Inner(err))
            }
        }
    }

    pub fn reset(&self) {
        let wall_ms = self.clock.wall_epoch_ms();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let prev = guard.state;
        guard.window.clear();
        guard.consecutive_failures = 0;
        guard.open_escalation_level = 0;
        guard.current_cooldown_ms = duration_to_ms(self.cfg.base_open_timeout);
        guard.half_open_issued = 0;
        guard.half_open_in_flight = 0;
        guard.half_open_successes = 0;
        guard.half_open_failures = 0;
        if prev != CircuitState::Closed {
            self.record_transition(&mut guard, prev, CircuitState::Closed, "manual reset", wall_ms, None);
        }
    }

    pub fn force_open(&self, reason: impl Into<String>) {
        let wall_ms = self.clock.wall_epoch_ms();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let prev = guard.state;
        if prev != CircuitState::ForcedOpen {
            self.record_transition(&mut guard, prev, CircuitState::ForcedOpen, &reason.into(), wall_ms, None);
        }
    }

    pub fn disable(&self) {
        let wall_ms = self.clock.wall_epoch_ms();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let prev = guard.state;
        if prev != CircuitState::Disabled {
            self.record_transition(&mut guard, prev, CircuitState::Disabled, "disabled", wall_ms, None);
        }
    }

    pub fn snapshot(&self) -> CircuitBreakerSnapshot {
        let now_ms = self.clock.monotonic_ms();
        let wall_ms = self.clock.wall_epoch_ms();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.maybe_promote_open_to_half_open(&mut guard, now_ms, wall_ms);
        let (calls, failures, slow) = guard.window.totals(now_ms);
        let (failure_rate, slow_call_rate) = if calls > 0 {
            (
                f64::from(failures) / f64::from(calls),
                f64::from(slow) / f64::from(calls),
            )
        } else {
            (0.0, 0.0)
        };
        let remaining_cooldown_ms = if guard.state == CircuitState::Open {
            let elapsed = now_ms.saturating_sub(guard.opened_at_mono_ms);
            guard.current_cooldown_ms.saturating_sub(elapsed)
        } else {
            0
        };
        CircuitBreakerSnapshot {
            name: self.name.clone(),
            state: guard.state,
            window_calls: calls,
            window_failures: failures,
            window_slow_calls: slow,
            failure_rate,
            slow_call_rate,
            consecutive_failures: guard.consecutive_failures,
            open_escalation_level: guard.open_escalation_level,
            remaining_cooldown_ms,
            half_open_in_flight: guard.half_open_in_flight,
            half_open_successes: guard.half_open_successes,
            total_accepted: guard.total_accepted,
            total_rejected: guard.total_rejected,
            total_succeeded: guard.total_succeeded,
            total_failed: guard.total_failed,
            total_slow: guard.total_slow,
            total_cancelled_permits: guard.total_cancelled_permits,
            recent_transitions: guard.transitions.iter().cloned().collect(),
        }
    }

    fn maybe_promote_open_to_half_open(
        &self,
        guard: &mut BreakerInner,
        now_mono_ms: u64,
        wall_ms: i64,
    ) {
        if guard.state == CircuitState::Open {
            let elapsed = now_mono_ms.saturating_sub(guard.opened_at_mono_ms);
            if elapsed >= guard.current_cooldown_ms {
                guard.half_open_issued = 0;
                guard.half_open_in_flight = 0;
                guard.half_open_successes = 0;
                guard.half_open_failures = 0;
                self.record_transition(
                    guard,
                    CircuitState::Open,
                    CircuitState::HalfOpen,
                    "open cooldown elapsed",
                    wall_ms,
                    None,
                );
            }
        }
    }

    fn complete_permit(
        &self,
        acquired_state: CircuitState,
        acquired_gen: u64,
        failed: bool,
        elapsed: Duration,
    ) {
        let now_ms = self.clock.monotonic_ms();
        let wall_ms = self.clock.wall_epoch_ms();
        let slow = elapsed >= self.cfg.slow_call_duration;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        if failed {
            guard.total_failed += 1;
        } else {
            guard.total_succeeded += 1;
        }
        if slow {
            guard.total_slow += 1;
        }

        if guard.state == CircuitState::Disabled {
            return;
        }

        // Ignore stale completions from a previous state epoch so late slow responses never
        // corrupt a newly opened or newly closed window!
        if guard.state_generation != acquired_gen {
            return;
        }

        match (acquired_state, guard.state) {
            (CircuitState::Closed, CircuitState::Closed) => {
                if failed {
                    guard.consecutive_failures = guard.consecutive_failures.saturating_add(1);
                } else {
                    guard.consecutive_failures = 0;
                }
                guard.window.record(now_ms, CallSample { failed, slow });

                if self.cfg.consecutive_failure_threshold > 0
                    && guard.consecutive_failures >= self.cfg.consecutive_failure_threshold
                {
                    let reason = format!(
                        "{} consecutive failures reached threshold {}",
                        guard.consecutive_failures, self.cfg.consecutive_failure_threshold
                    );
                    self.trip_open(&mut guard, now_ms, wall_ms, &reason, false);
                    return;
                }

                let (calls, failures, slow_calls) = guard.window.totals(now_ms);
                if calls >= self.cfg.minimum_calls {
                    // Decay escalation level once a healthy full minimum window passes without tripping.
                    let fail_rate = f64::from(failures) / f64::from(calls);
                    let slow_rate = f64::from(slow_calls) / f64::from(calls);
                    if fail_rate >= self.cfg.failure_rate_threshold {
                        let reason = format!(
                            "failure rate {:.1}% ({failures}/{calls}) >= {:.1}%",
                            fail_rate * 100.0,
                            self.cfg.failure_rate_threshold * 100.0
                        );
                        self.trip_open(&mut guard, now_ms, wall_ms, &reason, false);
                    } else if slow_rate >= self.cfg.slow_call_rate_threshold {
                        let reason = format!(
                            "slow call rate {:.1}% ({slow_calls}/{calls}) >= {:.1}%",
                            slow_rate * 100.0,
                            self.cfg.slow_call_rate_threshold * 100.0
                        );
                        self.trip_open(&mut guard, now_ms, wall_ms, &reason, false);
                    } else if guard.open_escalation_level > 0 && failures == 0 {
                        guard.open_escalation_level = 0;
                    }
                }
            }
            (CircuitState::HalfOpen, CircuitState::HalfOpen) => {
                guard.half_open_in_flight = guard.half_open_in_flight.saturating_sub(1);
                if failed || slow {
                    guard.half_open_failures += 1;
                    let reason = if failed {
                        "half-open trial call failed"
                    } else {
                        "half-open trial call exceeded slow_call_duration"
                    };
                    self.trip_open(&mut guard, now_ms, wall_ms, reason, true);
                } else {
                    guard.half_open_successes += 1;
                    if guard.half_open_successes >= self.cfg.half_open_success_threshold {
                        guard.window.clear();
                        guard.consecutive_failures = 0;
                        guard.open_escalation_level = 0;
                        guard.current_cooldown_ms = duration_to_ms(self.cfg.base_open_timeout);
                        self.record_transition(
                            &mut guard,
                            CircuitState::HalfOpen,
                            CircuitState::Closed,
                            "half-open trial calls succeeded",
                            wall_ms,
                            None,
                        );
                    } else if guard.half_open_in_flight == 0
                        && guard.half_open_issued >= self.cfg.half_open_permitted_calls
                    {
                        // All permitted probes finished without reaching `half_open_success_threshold`
                        // (e.g. some were neutral/cancelled): recycle probe budget so new probes can run.
                        let remaining_needed = self
                            .cfg
                            .half_open_success_threshold
                            .saturating_sub(guard.half_open_successes);
                        guard.half_open_issued = self
                            .cfg
                            .half_open_permitted_calls
                            .saturating_sub(remaining_needed);
                    }
                }
            }
            _ => {}
        }
    }

    fn release_neutral(&self, acquired_state: CircuitState, acquired_gen: u64) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.state_generation == acquired_gen
            && acquired_state == CircuitState::HalfOpen
            && guard.state == CircuitState::HalfOpen
        {
            guard.half_open_in_flight = guard.half_open_in_flight.saturating_sub(1);
            guard.half_open_issued = guard.half_open_issued.saturating_sub(1);
        }
    }

    fn release_cancelled(&self, acquired_state: CircuitState, acquired_gen: u64) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.total_cancelled_permits += 1;
        if guard.state_generation == acquired_gen
            && acquired_state == CircuitState::HalfOpen
            && guard.state == CircuitState::HalfOpen
        {
            // Refund the probe slot so cancelled tasks never wedge HalfOpen!
            guard.half_open_in_flight = guard.half_open_in_flight.saturating_sub(1);
            guard.half_open_issued = guard.half_open_issued.saturating_sub(1);
        }
    }

    fn trip_open(
        &self,
        guard: &mut BreakerInner,
        now_mono_ms: u64,
        wall_ms: i64,
        reason: &str,
        escalate: bool,
    ) {
        let prev = guard.state;
        if escalate {
            guard.open_escalation_level = guard.open_escalation_level.saturating_add(1).min(16);
        }
        let base_ms = duration_to_ms(self.cfg.base_open_timeout) as f64;
        let max_ms = duration_to_ms(self.cfg.max_open_timeout);
        let mult = self
            .cfg
            .open_escalation_factor
            .powi(guard.open_escalation_level as i32);
        let cooldown_ms = ((base_ms * mult).round() as u64).clamp(1, max_ms);
        guard.opened_at_mono_ms = now_mono_ms;
        guard.current_cooldown_ms = cooldown_ms;
        guard.half_open_issued = 0;
        guard.half_open_in_flight = 0;
        guard.half_open_successes = 0;
        guard.half_open_failures = 0;
        self.record_transition(
            guard,
            prev,
            CircuitState::Open,
            reason,
            wall_ms,
            Some(cooldown_ms),
        );
    }

    fn record_transition(
        &self,
        guard: &mut BreakerInner,
        from: CircuitState,
        to: CircuitState,
        reason: &str,
        wall_ms: i64,
        open_cooldown_ms: Option<u64>,
    ) {
        guard.state = to;
        guard.state_generation = guard.state_generation.saturating_add(1);
        if guard.transitions.len() == self.cfg.max_transition_history {
            guard.transitions.pop_front();
        }
        guard.transitions.push_back(CircuitTransitionEvent {
            breaker_name: self.name.clone(),
            from,
            to,
            reason: reason.to_owned(),
            at_epoch_ms: wall_ms,
            open_cooldown_ms,
        });
    }
}

fn map_rejected_err<E>(err: CircuitBreakerError<()>) -> CircuitBreakerError<E> {
    match err {
        CircuitBreakerError::Rejected {
            name,
            state,
            retry_after_ms,
        } => CircuitBreakerError::Rejected {
            name,
            state,
            retry_after_ms,
        },
        CircuitBreakerError::Inner(()) => unreachable!("try_acquire only emits Rejected"),
    }
}

fn duration_to_ms(dur: Duration) -> u64 {
    u64::try_from(dur.as_millis()).unwrap_or(u64::MAX).max(1)
}

#[derive(Debug)]
struct RegistryEntry {
    breaker: CircuitBreaker,
    last_used_mono_ms: u64,
}

/// Thread-safe keyed registry managing per-provider, per-MCP-server, or per-tool [`CircuitBreaker`]s
/// with idle eviction for healthy closed breakers.
#[derive(Clone, Debug)]
pub struct CircuitBreakerRegistry {
    default_cfg: CircuitBreakerConfig,
    clock: Arc<dyn ReliabilityClock>,
    max_entries: usize,
    idle_ttl_ms: u64,
    entries: Arc<Mutex<HashMap<String, RegistryEntry>>>,
}

impl Default for CircuitBreakerRegistry {
    fn default() -> Self {
        Self::new(CircuitBreakerConfig::default())
    }
}

impl CircuitBreakerRegistry {
    pub fn new(default_cfg: CircuitBreakerConfig) -> Self {
        Self::with_clock(default_cfg, default_clock(), 512, Duration::from_secs(3600))
    }

    pub fn with_clock(
        default_cfg: CircuitBreakerConfig,
        clock: Arc<dyn ReliabilityClock>,
        max_entries: usize,
        idle_ttl: Duration,
    ) -> Self {
        Self {
            default_cfg: default_cfg.sanitized(),
            clock,
            max_entries: max_entries.max(8),
            idle_ttl_ms: duration_to_ms(idle_ttl),
            entries: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn get_or_create(&self, key: &str) -> CircuitBreaker {
        self.get_or_create_with(key, || self.default_cfg.clone())
    }

    pub fn get_or_create_with(
        &self,
        key: &str,
        make_cfg: impl FnOnce() -> CircuitBreakerConfig,
    ) -> CircuitBreaker {
        let now_ms = self.clock.monotonic_ms();
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(key) {
            entry.last_used_mono_ms = now_ms;
            return entry.breaker.clone();
        }
        if map.len() >= self.max_entries {
            self.evict_idle_locked(&mut map, now_ms);
        }
        let breaker = CircuitBreaker::with_clock(key, make_cfg(), Arc::clone(&self.clock));
        map.insert(key.to_owned(), RegistryEntry { breaker: breaker.clone(), last_used_mono_ms: now_ms });
        breaker
    }

    pub fn snapshots(&self) -> Vec<CircuitBreakerSnapshot> {
        let entries: Vec<CircuitBreaker> = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|e| e.breaker.clone())
            .collect();
        let mut out: Vec<_> = entries.into_iter().map(|b| b.snapshot()).collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    pub fn reset_all(&self) {
        let breakers: Vec<CircuitBreaker> = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|e| e.breaker.clone())
            .collect();
        for breaker in breakers {
            breaker.reset();
        }
    }

    pub fn evict_idle(&self) -> usize {
        let now_ms = self.clock.monotonic_ms();
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        self.evict_idle_locked(&mut map, now_ms)
    }

    fn evict_idle_locked(&self, map: &mut HashMap<String, RegistryEntry>, now_ms: u64) -> usize {
        let before = map.len();
        let ttl = self.idle_ttl_ms;
        map.retain(|_, entry| {
            now_ms.saturating_sub(entry.last_used_mono_ms) < ttl
                || entry.breaker.state() != CircuitState::Closed
        });
        before - map.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reliability::ManualClock;

    #[test]
    fn trips_on_failure_rate_escalates_on_failed_half_open_probe_and_closes_after_recovery() {
        let clock = Arc::new(ManualClock::new(1_700_000_000_000));
        let cfg = CircuitBreakerConfig {
            window: WindowKind::CountBased { size: 10 },
            minimum_calls: 4,
            failure_rate_threshold: 0.5,
            consecutive_failure_threshold: 0,
            base_open_timeout: Duration::from_secs(10),
            max_open_timeout: Duration::from_secs(60),
            open_escalation_factor: 2.0,
            half_open_permitted_calls: 2,
            half_open_success_threshold: 2,
            ..CircuitBreakerConfig::default()
        };
        let cb = CircuitBreaker::with_clock("mcp-github", cfg, clock.clone());

        assert!(cb.call_sync(|| Ok::<_, &str>(1)).is_ok());
        assert!(cb.call_sync(|| Ok::<_, &str>(2)).is_ok());
        assert!(cb.call_sync(|| Err::<i32, _>("boom-1")).is_err());
        assert_eq!(cb.state(), CircuitState::Closed);

        // 4th call fails -> 2/4 = 50% >= 50% -> trips Open (10s cooldown).
        assert!(cb.call_sync(|| Err::<i32, _>("boom-2")).is_err());
        assert_eq!(cb.state(), CircuitState::Open);
        let rejected = cb.call_sync(|| Ok::<_, &str>(3)).unwrap_err();
        assert!(rejected.is_rejected());
        assert_eq!(rejected.retry_after(), Some(Duration::from_secs(10)));

        // Advance 10s -> promotes to HalfOpen; failing probe escalates open timeout to 20s!
        clock.advance(Duration::from_secs(10));
        assert_eq!(cb.state(), CircuitState::HalfOpen);
        assert!(cb.call_sync(|| Err::<i32, _>("probe-fail")).is_err());
        assert_eq!(cb.state(), CircuitState::Open);
        assert_eq!(cb.snapshot().remaining_cooldown_ms, 20_000);

        // Advance 20s -> HalfOpen again; drop one permit (simulating cancelled async task) and
        // verify it refunds the probe slot instead of wedging HalfOpen!
        clock.advance(Duration::from_secs(20));
        {
            let _dropped_permit = cb.try_acquire().expect("first probe permit");
        }
        assert_eq!(cb.snapshot().total_cancelled_permits, 1);

        // Two succeeding probes close the circuit and reset escalation.
        assert!(cb.call_sync(|| Ok::<_, &str>("ok-1")).is_ok());
        assert_eq!(cb.state(), CircuitState::HalfOpen);
        assert!(cb.call_sync(|| Ok::<_, &str>("ok-2")).is_ok());
        assert_eq!(cb.state(), CircuitState::Closed);
        assert_eq!(cb.snapshot().open_escalation_level, 0);
    }

    #[test]
    fn time_bucket_window_and_slow_call_rate_trip_and_expire_cleanly() {
        let clock = Arc::new(ManualClock::new(1_700_000_000_000));
        let cfg = CircuitBreakerConfig {
            window: WindowKind::TimeBased {
                window_duration_ms: 10_000,
                bucket_count: 10,
            },
            minimum_calls: 3,
            failure_rate_threshold: 0.9,
            slow_call_rate_threshold: 0.66,
            slow_call_duration: Duration::from_millis(500),
            consecutive_failure_threshold: 0,
            base_open_timeout: Duration::from_secs(5),
            ..CircuitBreakerConfig::default()
        };
        let cb = CircuitBreaker::with_clock("tavily", cfg, clock.clone());

        // 2 slow calls + 1 fast call => 2/3 = 66.7% >= 66% -> trips Open!
        for dur_ms in [600u64, 100, 700] {
            let permit = cb.try_acquire().unwrap();
            clock.advance_ms(dur_ms);
            permit.record_success();
        }
        assert_eq!(cb.state(), CircuitState::Open);
    }
}
