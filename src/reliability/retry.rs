//! Exponential backoff, AWS-style decorrelated jitter, server `Retry-After` hints, and
//! sliding-window anti-storm [`RetryBudget`] with async cancellation and circuit-breaker composability.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rand::Rng as _;
use tokio_util::sync::CancellationToken;

use serde::{Deserialize, Serialize};

use super::circuit_breaker::{CircuitBreaker, CircuitBreakerError};
use super::{ReliabilityClock, default_clock};

/// Jitter distribution strategy applied on top of exponential or stateful backoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JitterKind {
    /// AWS Architecture standard stateful decorrelated jitter:
    /// `sleep_n = min(max_delay, uniform(base_delay, prev_sleep * 3))`.
    Decorrelated,
    /// `sleep_n = uniform(0, min(max_delay, base_delay * factor^(attempt - 1)))`.
    Full,
    /// `cap = min(max_delay, base_delay * factor^(attempt - 1)); sleep_n = cap/2 + uniform(0, cap/2)`.
    Equal,
    /// Deterministic `min(max_delay, base_delay * factor^(attempt - 1))` without random jitter.
    None,
}

/// Parametric backoff generator supporting deterministic seeding for repeatable simulation/tests.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackoffPolicy {
    pub base_delay: Duration,
    pub max_delay: Duration,
    pub multiplier: f64,
    pub jitter: JitterKind,
}

impl Default for BackoffPolicy {
    fn default() -> Self {
        Self {
            base_delay: Duration::from_millis(200),
            max_delay: Duration::from_secs(30),
            multiplier: 2.0,
            jitter: JitterKind::Decorrelated,
        }
    }
}

impl BackoffPolicy {
    pub fn decorrelated(base_delay: Duration, max_delay: Duration) -> Self {
        Self {
            base_delay,
            max_delay,
            multiplier: 3.0,
            jitter: JitterKind::Decorrelated,
        }
    }

    pub fn sanitized(&self) -> Self {
        let base = self.base_delay.max(Duration::from_millis(1));
        let max = self.max_delay.max(base);
        Self {
            base_delay: base,
            max_delay: max,
            multiplier: self.multiplier.clamp(1.0, 10.0),
            jitter: self.jitter,
        }
    }

    /// Computes the delay before retry `attempt` (`1`-based: `attempt == 1` is the delay after
    /// the initial call failed), given `prev_delay` and a uniform random draw `unit_sample` in `[0.0, 1.0]`.
    pub fn compute_delay_with_sample(
        &self,
        attempt: u32,
        prev_delay: Option<Duration>,
        unit_sample: f64,
    ) -> Duration {
        let p = self.sanitized();
        let u = unit_sample.clamp(0.0, 1.0);
        let base_ms = p.base_delay.as_secs_f64() * 1000.0;
        let max_ms = p.max_delay.as_secs_f64() * 1000.0;
        let exp_idx = attempt.saturating_sub(1).min(30) as i32;
        let exp_cap_ms = (base_ms * p.multiplier.powi(exp_idx)).min(max_ms);

        let chosen_ms = match p.jitter {
            JitterKind::None => exp_cap_ms,
            JitterKind::Full => u * exp_cap_ms,
            JitterKind::Equal => 0.5 * exp_cap_ms + 0.5 * u * exp_cap_ms,
            JitterKind::Decorrelated => {
                let prev_ms = prev_delay
                    .map(|d| d.as_secs_f64() * 1000.0)
                    .unwrap_or(base_ms)
                    .max(base_ms);
                let upper = (prev_ms * p.multiplier.max(3.0)).max(base_ms);
                let raw = base_ms + u * (upper - base_ms);
                raw.min(max_ms)
            }
        };

        Duration::from_micros((chosen_ms * 1000.0).round().max(0.0) as u64).min(p.max_delay)
    }

    /// Computes the next backoff delay using thread-local OS/CSPRNG randomness.
    pub fn next_delay(&self, attempt: u32, prev_delay: Option<Duration>) -> Duration {
        let sample: f64 = rand::rng().random_range(0.0..=1.0);
        self.compute_delay_with_sample(attempt, prev_delay, sample)
    }
}

/// Hint returned by an error classifier to steer retry decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryHint {
    /// Error is transient; sleep according to [`BackoffPolicy`].
    Transient,
    /// Upstream returned an explicit `Retry-After` or rate-limit reset delay.
    RetryAfter(Duration),
    /// Error is permanent (e.g. HTTP 400/401/403/404, invalid schema); abort immediately.
    Permanent,
}

/// Decision recorded after an unsuccessful attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryDecision {
    ScheduledRetry { delay_ms: u64 },
    AbortedPermanent,
    AbortedMaxAttempts,
    AbortedDeadlineExceeded,
    AbortedBudgetExhausted,
    AbortedCircuitOpen,
    AbortedCancelled,
}

/// Outcome classification of one attempt in [`RetryOutcome::attempts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptOutcome {
    Succeeded,
    Failed,
    TimedOut,
    CircuitRejected,
}

/// Per-attempt telemetry captured by [`RetryExecutor`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttemptRecord {
    /// 1-based attempt index (`1` = initial execution, `2` = first retry, ...).
    pub attempt: u32,
    pub outcome: AttemptOutcome,
    pub duration_ms: u64,
    pub decision: Option<RetryDecision>,
}

/// Successful completion wrapper carrying full attempt history and total elapsed duration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetryOutcome<T> {
    pub value: T,
    pub attempts: Vec<AttemptRecord>,
    pub total_elapsed_ms: u64,
}

/// Terminal error returned by [`RetryExecutor`] when retries cannot recover.
#[derive(Debug, thiserror::Error)]
pub enum RetryError<E> {
    #[error("operation failed permanently on attempt {attempt}: {source}")]
    Permanent {
        attempt: u32,
        attempts: Vec<AttemptRecord>,
        #[source]
        source: E,
    },
    #[error("exhausted {attempts_made} attempts ({reason:?}): {last_error}")]
    Exhausted {
        attempts_made: u32,
        reason: RetryDecision,
        attempts: Vec<AttemptRecord>,
        #[source]
        last_error: E,
    },
    #[error("attempt {attempt} timed out after {timeout_ms}ms")]
    AttemptTimeout {
        attempt: u32,
        timeout_ms: u64,
        attempts: Vec<AttemptRecord>,
    },
    #[error("circuit breaker `{breaker}` rejected attempt {attempt} (retry after {retry_after_ms}ms)")]
    CircuitRejected {
        breaker: String,
        attempt: u32,
        retry_after_ms: u64,
        attempts: Vec<AttemptRecord>,
    },
    #[error("retry loop cancelled on attempt {attempt}")]
    Cancelled {
        attempt: u32,
        attempts: Vec<AttemptRecord>,
    },
}

impl<E> RetryError<E> {
    pub fn attempts(&self) -> &[AttemptRecord] {
        match self {
            Self::Permanent { attempts, .. }
            | Self::Exhausted { attempts, .. }
            | Self::AttemptTimeout { attempts, .. }
            | Self::CircuitRejected { attempts, .. }
            | Self::Cancelled { attempts, .. } => attempts,
        }
    }

    pub fn into_inner(self) -> Option<E> {
        match self {
            Self::Permanent { source, .. } => Some(source),
            Self::Exhausted { last_error, .. } => Some(last_error),
            _ => None,
        }
    }
}

/// Configuration for sliding-window retry-storm suppression ([`RetryBudget`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetryBudgetConfig {
    /// Sliding window span across which first-try requests and retries are measured.
    pub window_duration: Duration,
    /// Number of buckets subdividing `window_duration`.
    pub bucket_count: usize,
    /// Maximum allowed ratio `retries / first_attempts` (e.g. `0.20` = at most 20% retry overhead).
    pub max_retry_ratio: f64,
    /// Guaranteed baseline retries permitted per window even at low request volume so quiet
    /// background tasks (e.g. nightly archivist or single cron probe) can still retry!
    pub min_retries_per_window: u32,
}

impl Default for RetryBudgetConfig {
    fn default() -> Self {
        Self {
            window_duration: Duration::from_secs(10),
            bucket_count: 10,
            max_retry_ratio: 0.20,
            min_retries_per_window: 10,
        }
    }
}

/// Diagnostic snapshot of a [`RetryBudget`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetryBudgetSnapshot {
    pub window_first_attempts: u32,
    pub window_retries_used: u32,
    pub window_retry_allowance: u32,
    pub current_retry_ratio: f64,
    pub exhausted: bool,
    pub total_retries_granted: u64,
    pub total_retries_denied: u64,
}

#[derive(Debug, Clone, Copy, Default)]
struct BudgetBucket {
    epoch_bucket: u64,
    first_attempts: u32,
    retries: u32,
}

#[derive(Debug)]
struct BudgetInner {
    buckets: Vec<BudgetBucket>,
    bucket_span_ms: u64,
    total_granted: u64,
    total_denied: u64,
}

/// Sliding-window retry budget preventing cascading retry amplification storms during outages.
#[derive(Clone, Debug)]
pub struct RetryBudget {
    cfg: RetryBudgetConfig,
    clock: Arc<dyn ReliabilityClock>,
    inner: Arc<Mutex<BudgetInner>>,
}

impl Default for RetryBudget {
    fn default() -> Self {
        Self::new(RetryBudgetConfig::default())
    }
}

impl RetryBudget {
    pub fn new(cfg: RetryBudgetConfig) -> Self {
        Self::with_clock(cfg, default_clock())
    }

    pub fn with_clock(cfg: RetryBudgetConfig, clock: Arc<dyn ReliabilityClock>) -> Self {
        let bucket_count = cfg.bucket_count.clamp(2, 120);
        let dur_ms = u64::try_from(cfg.window_duration.as_millis())
            .unwrap_or(10_000)
            .max(bucket_count as u64 * 50);
        let span = (dur_ms / bucket_count as u64).max(1);
        let sanitized = RetryBudgetConfig {
            window_duration: Duration::from_millis(dur_ms),
            bucket_count,
            max_retry_ratio: cfg.max_retry_ratio.clamp(0.0, 2.0),
            min_retries_per_window: cfg.min_retries_per_window,
        };
        Self {
            cfg: sanitized,
            clock,
            inner: Arc::new(Mutex::new(BudgetInner {
                buckets: vec![BudgetBucket::default(); bucket_count],
                bucket_span_ms: span,
                total_granted: 0,
                total_denied: 0,
            })),
        }
    }

    /// Records a normal first-try attempt (`attempt == 1`), replenishing proportional retry capacity.
    pub fn record_initial_attempt(&self) {
        let now_ms = self.clock.monotonic_ms();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot = Self::active_slot_mut(&mut guard, now_ms);
        slot.first_attempts = slot.first_attempts.saturating_add(1);
    }

    /// Requests permission to perform one retry attempt, returning `false` if the sliding window's
    /// retry budget is currently exhausted.
    pub fn try_withdraw_retry(&self) -> bool {
        let now_ms = self.clock.monotonic_ms();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (first_attempts, retries_used) = Self::window_totals(&guard, now_ms);
        let allowance = self.allowance_for(first_attempts);
        if retries_used < allowance {
            let slot = Self::active_slot_mut(&mut guard, now_ms);
            slot.retries = slot.retries.saturating_add(1);
            guard.total_granted += 1;
            true
        } else {
            guard.total_denied += 1;
            false
        }
    }

    pub fn snapshot(&self) -> RetryBudgetSnapshot {
        let now_ms = self.clock.monotonic_ms();
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (first_attempts, retries_used) = Self::window_totals(&guard, now_ms);
        let allowance = self.allowance_for(first_attempts);
        let ratio = if first_attempts > 0 {
            f64::from(retries_used) / f64::from(first_attempts)
        } else {
            0.0
        };
        RetryBudgetSnapshot {
            window_first_attempts: first_attempts,
            window_retries_used: retries_used,
            window_retry_allowance: allowance,
            current_retry_ratio: ratio,
            exhausted: retries_used >= allowance,
            total_retries_granted: guard.total_granted,
            total_retries_denied: guard.total_denied,
        }
    }

    fn allowance_for(&self, first_attempts: u32) -> u32 {
        let proportional = (f64::from(first_attempts) * self.cfg.max_retry_ratio).floor() as u32;
        proportional.saturating_add(self.cfg.min_retries_per_window)
    }

    fn active_slot_mut(guard: &mut BudgetInner, now_ms: u64) -> &mut BudgetBucket {
        let epoch_bucket = (now_ms / guard.bucket_span_ms).saturating_add(1);
        let idx = (epoch_bucket as usize) % guard.buckets.len();
        let slot = &mut guard.buckets[idx];
        if slot.epoch_bucket != epoch_bucket {
            *slot = BudgetBucket {
                epoch_bucket,
                first_attempts: 0,
                retries: 0,
            };
        }
        slot
    }

    fn window_totals(guard: &BudgetInner, now_ms: u64) -> (u32, u32) {
        let current = (now_ms / guard.bucket_span_ms).saturating_add(1);
        let min_active = current.saturating_sub(guard.buckets.len() as u64 - 1);
        let mut first = 0u32;
        let mut retries = 0u32;
        for b in &guard.buckets {
            if b.epoch_bucket >= min_active && b.epoch_bucket <= current {
                first = first.saturating_add(b.first_attempts);
                retries = retries.saturating_add(b.retries);
            }
        }
        (first, retries)
    }
}

/// Execution policy for [`RetryExecutor`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetryConfig {
    /// Total maximum attempts including the initial call (`1` = no retries, max `32`).
    pub max_attempts: u32,
    pub backoff: BackoffPolicy,
    /// Optional per-attempt timeout (`None` disables per-attempt timeout).
    pub attempt_timeout: Option<Duration>,
    /// Optional end-to-end deadline bounding all attempts + backoff sleeps combined.
    pub total_deadline: Option<Duration>,
    /// Whether an attempt timeout (`attempt_timeout`) is treated as retryable when budget & deadline permit.
    pub retry_on_timeout: bool,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_attempts: 4,
            backoff: BackoffPolicy::default(),
            attempt_timeout: Some(Duration::from_secs(30)),
            total_deadline: Some(Duration::from_secs(90)),
            retry_on_timeout: true,
        }
    }
}

/// Composable async retry executor combining [`RetryConfig`], optional [`RetryBudget`],
/// optional [`CircuitBreaker`], and cooperative [`CancellationToken`] shutdown.
#[derive(Clone, Debug)]
pub struct RetryExecutor {
    cfg: RetryConfig,
    budget: Option<RetryBudget>,
    breaker: Option<CircuitBreaker>,
    clock: Arc<dyn ReliabilityClock>,
    deterministic_seed: Option<u64>,
}

impl RetryExecutor {
    pub fn new(cfg: RetryConfig) -> Self {
        Self {
            cfg,
            budget: None,
            breaker: None,
            clock: default_clock(),
            deterministic_seed: None,
        }
    }

    pub fn with_budget(mut self, budget: RetryBudget) -> Self {
        self.budget = Some(budget);
        self
    }

    pub fn with_circuit_breaker(mut self, breaker: CircuitBreaker) -> Self {
        self.breaker = Some(breaker);
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn ReliabilityClock>) -> Self {
        self.clock = clock;
        self
    }

    /// Enables deterministic pseudo-random jitter using a splitmix64 stream (useful in tests
    /// and reproducible benchmarks).
    pub fn with_seed(mut self, seed: u64) -> Self {
        self.deterministic_seed = Some(seed);
        self
    }

    /// Executes `operation(attempt)` (`attempt` is `1..=max_attempts`), using `classify(&err)`
    /// to determine [`RetryHint`] and aborting promptly on `cancel`.
    pub async fn execute<T, E, Op, Fut>(
        &self,
        cancel: Option<&CancellationToken>,
        mut operation: Op,
        mut classify: impl FnMut(&E) -> RetryHint,
    ) -> Result<RetryOutcome<T>, RetryError<E>>
    where
        Op: FnMut(u32) -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        let max_attempts = self.cfg.max_attempts.clamp(1, 32);
        let start_ms = self.clock.monotonic_ms();
        let mut attempts = Vec::with_capacity(max_attempts as usize);
        let mut prev_delay: Option<Duration> = None;
        let mut prng_state = self.deterministic_seed;

        if let Some(ref budget) = self.budget {
            budget.record_initial_attempt();
        }

        for attempt in 1..=max_attempts {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(RetryError::Cancelled { attempt, attempts });
            }

            let attempt_start_ms = self.clock.monotonic_ms();
            let permit = if let Some(ref cb) = self.breaker {
                match cb.try_acquire() {
                    Ok(p) => Some(p),
                    Err(CircuitBreakerError::Rejected { name, retry_after_ms, .. }) => {
                        attempts.push(AttemptRecord {
                            attempt,
                            outcome: AttemptOutcome::CircuitRejected,
                            duration_ms: 0,
                            decision: Some(RetryDecision::AbortedCircuitOpen),
                        });
                        return Err(RetryError::CircuitRejected {
                            breaker: name,
                            attempt,
                            retry_after_ms,
                            attempts,
                        });
                    }
                    Err(CircuitBreakerError::Inner(())) => unreachable!(),
                }
            } else {
                None
            };

            let effective_timeout = self.compute_attempt_timeout(start_ms, attempt_start_ms);
            if effective_timeout == Some(Duration::ZERO) {
                if let Some(p) = permit {
                    p.record_neutral();
                }
                return Err(RetryError::AttemptTimeout { attempt, timeout_ms: 0, attempts });
            }

            let exec_res = run_single_attempt(operation(attempt), effective_timeout, cancel).await;
            let dur_ms = self.clock.monotonic_ms().saturating_sub(attempt_start_ms);
            let push_rec = |list: &mut Vec<AttemptRecord>, outcome, decision| {
                list.push(AttemptRecord { attempt, outcome, duration_ms: dur_ms, decision });
            };

            match exec_res {
                SingleAttempt::Cancelled => {
                    if let Some(p) = permit {
                        p.record_neutral();
                    }
                    return Err(RetryError::Cancelled { attempt, attempts });
                }
                SingleAttempt::TimedOut(t_ms) => {
                    if let Some(p) = permit {
                        p.record_failure();
                    }
                    if !self.cfg.retry_on_timeout || attempt >= max_attempts {
                        let dec = if attempt >= max_attempts {
                            RetryDecision::AbortedMaxAttempts
                        } else {
                            RetryDecision::AbortedPermanent
                        };
                        push_rec(&mut attempts, AttemptOutcome::TimedOut, Some(dec));
                        return Err(RetryError::AttemptTimeout { attempt, timeout_ms: t_ms, attempts });
                    }
                    let delay = self.sample_backoff(attempt, prev_delay, &mut prng_state);
                    match self.authorize_retry_delay(start_ms, delay) {
                        Ok(sleep_dur) => {
                            prev_delay = Some(sleep_dur);
                            let delay_ms = u64::try_from(sleep_dur.as_millis()).unwrap_or(u64::MAX);
                            push_rec(&mut attempts, AttemptOutcome::TimedOut, Some(RetryDecision::ScheduledRetry { delay_ms }));
                            if !sleep_cancellable(sleep_dur, cancel).await {
                                return Err(RetryError::Cancelled { attempt: attempt + 1, attempts });
                            }
                        }
                        Err(abort_dec) => {
                            push_rec(&mut attempts, AttemptOutcome::TimedOut, Some(abort_dec));
                            return Err(RetryError::AttemptTimeout { attempt, timeout_ms: t_ms, attempts });
                        }
                    }
                }
                SingleAttempt::Completed(Ok(value)) => {
                    if let Some(p) = permit {
                        p.record_success();
                    }
                    push_rec(&mut attempts, AttemptOutcome::Succeeded, None);
                    let total_elapsed_ms = self.clock.monotonic_ms().saturating_sub(start_ms);
                    return Ok(RetryOutcome { value, attempts, total_elapsed_ms });
                }
                SingleAttempt::Completed(Err(err)) => {
                    let hint = classify(&err);
                    if let Some(p) = permit {
                        match hint {
                            RetryHint::Permanent => p.record_neutral(),
                            RetryHint::Transient | RetryHint::RetryAfter(_) => p.record_failure(),
                        }
                    }
                    if hint == RetryHint::Permanent {
                        push_rec(&mut attempts, AttemptOutcome::Failed, Some(RetryDecision::AbortedPermanent));
                        return Err(RetryError::Permanent { attempt, attempts, source: err });
                    }
                    if attempt >= max_attempts {
                        push_rec(&mut attempts, AttemptOutcome::Failed, Some(RetryDecision::AbortedMaxAttempts));
                        return Err(RetryError::Exhausted {
                            attempts_made: attempt,
                            reason: RetryDecision::AbortedMaxAttempts,
                            attempts,
                            last_error: err,
                        });
                    }
                    let candidate_delay = match hint {
                        RetryHint::RetryAfter(w) => w.min(self.cfg.backoff.sanitized().max_delay),
                        RetryHint::Transient => self.sample_backoff(attempt, prev_delay, &mut prng_state),
                        RetryHint::Permanent => unreachable!(),
                    };
                    match self.authorize_retry_delay(start_ms, candidate_delay) {
                        Ok(sleep_dur) => {
                            prev_delay = Some(sleep_dur);
                            let delay_ms = u64::try_from(sleep_dur.as_millis()).unwrap_or(u64::MAX);
                            push_rec(&mut attempts, AttemptOutcome::Failed, Some(RetryDecision::ScheduledRetry { delay_ms }));
                            if !sleep_cancellable(sleep_dur, cancel).await {
                                return Err(RetryError::Cancelled { attempt: attempt + 1, attempts });
                            }
                        }
                        Err(reason) => {
                            push_rec(&mut attempts, AttemptOutcome::Failed, Some(reason));
                            return Err(RetryError::Exhausted {
                                attempts_made: attempt,
                                reason,
                                attempts,
                                last_error: err,
                            });
                        }
                    }
                }
            }
        }

        unreachable!("loop returns on final attempt")
    }

    fn compute_attempt_timeout(&self, start_ms: u64, now_ms: u64) -> Option<Duration> {
        let remaining_deadline = self.cfg.total_deadline.map(|total| {
            let elapsed = Duration::from_millis(now_ms.saturating_sub(start_ms));
            total.saturating_sub(elapsed)
        });
        match (self.cfg.attempt_timeout, remaining_deadline) {
            (Some(a), Some(d)) => Some(a.min(d)),
            (Some(a), None) => Some(a),
            (None, Some(d)) => Some(d),
            (None, None) => None,
        }
    }

    fn sample_backoff(
        &self,
        attempt: u32,
        prev_delay: Option<Duration>,
        prng_state: &mut Option<u64>,
    ) -> Duration {
        match prng_state {
            Some(state) => {
                let sample = splitmix64_unit(state);
                self.cfg
                    .backoff
                    .compute_delay_with_sample(attempt, prev_delay, sample)
            }
            None => self.cfg.backoff.next_delay(attempt, prev_delay),
        }
    }

    fn authorize_retry_delay(
        &self,
        start_ms: u64,
        delay: Duration,
    ) -> Result<Duration, RetryDecision> {
        if let Some(total) = self.cfg.total_deadline {
            let elapsed = Duration::from_millis(self.clock.monotonic_ms().saturating_sub(start_ms));
            if elapsed.saturating_add(delay) >= total {
                return Err(RetryDecision::AbortedDeadlineExceeded);
            }
        }
        if let Some(ref budget) = self.budget
            && !budget.try_withdraw_retry()
        {
            return Err(RetryDecision::AbortedBudgetExhausted);
        }
        Ok(delay)
    }
}

enum SingleAttempt<R> {
    Completed(R),
    TimedOut(u64),
    Cancelled,
}

async fn run_single_attempt<R, Fut>(
    fut: Fut,
    timeout: Option<Duration>,
    cancel: Option<&CancellationToken>,
) -> SingleAttempt<R>
where
    Fut: Future<Output = R>,
{
    match (timeout, cancel) {
        (Some(dur), Some(tok)) => {
            tokio::select! {
                biased;
                () = tok.cancelled() => SingleAttempt::Cancelled,
                res = tokio::time::timeout(dur, fut) => match res {
                    Ok(v) => SingleAttempt::Completed(v),
                    Err(_) => SingleAttempt::TimedOut(u64::try_from(dur.as_millis()).unwrap_or(u64::MAX)),
                }
            }
        }
        (Some(dur), None) => match tokio::time::timeout(dur, fut).await {
            Ok(v) => SingleAttempt::Completed(v),
            Err(_) => SingleAttempt::TimedOut(u64::try_from(dur.as_millis()).unwrap_or(u64::MAX)),
        },
        (None, Some(tok)) => {
            tokio::select! {
                biased;
                () = tok.cancelled() => SingleAttempt::Cancelled,
                v = fut => SingleAttempt::Completed(v),
            }
        }
        (None, None) => SingleAttempt::Completed(fut.await),
    }
}

async fn sleep_cancellable(dur: Duration, cancel: Option<&CancellationToken>) -> bool {
    if dur.is_zero() {
        return !cancel.is_some_and(CancellationToken::is_cancelled);
    }
    match cancel {
        Some(tok) => {
            tokio::select! {
                biased;
                () = tok.cancelled() => false,
                () = tokio::time::sleep(dur) => true,
            }
        }
        None => {
            tokio::time::sleep(dur).await;
            true
        }
    }
}

/// Fast deterministic SplitMix64 uniform `[0.0, 1.0]` sample without unsafe code.
fn splitmix64_unit(state: &mut u64) -> f64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    // Top 53 bits -> IEEE 754 double in [0, 1].
    ((z >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reliability::ManualClock;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn decorrelated_full_and_equal_jitter_stay_strictly_within_bounds() {
        let base = Duration::from_millis(100);
        let max = Duration::from_millis(2_500);
        let policy = BackoffPolicy::decorrelated(base, max);
        let mut prev = None;
        let mut seed = 42u64;
        for attempt in 1..=12 {
            let u = splitmix64_unit(&mut seed);
            let d = policy.compute_delay_with_sample(attempt, prev, u);
            assert!(d >= base && d <= max, "attempt {attempt}: {d:?}");
            prev = Some(d);
        }

        let equal = BackoffPolicy {
            base_delay: base,
            max_delay: max,
            multiplier: 2.0,
            jitter: JitterKind::Equal,
        };
        assert_eq!(
            equal.compute_delay_with_sample(1, None, 0.0),
            Duration::from_millis(50)
        );
        assert_eq!(
            equal.compute_delay_with_sample(1, None, 1.0),
            Duration::from_millis(100)
        );
    }

    #[test]
    fn retry_budget_throttles_amplification_storm_and_recovers_after_window() {
        let clock = Arc::new(ManualClock::new(1_700_000_000_000));
        let budget = RetryBudget::with_clock(
            RetryBudgetConfig {
                window_duration: Duration::from_secs(10),
                bucket_count: 10,
                max_retry_ratio: 0.25,
                min_retries_per_window: 2,
            },
            clock.clone(),
        );
        // 8 initial calls * 0.25 + 2 min = 4 retries permitted.
        for _ in 0..8 {
            budget.record_initial_attempt();
        }
        for _ in 0..4 {
            assert!(budget.try_withdraw_retry());
        }
        assert!(!budget.try_withdraw_retry());
        assert!(budget.snapshot().exhausted);

        // Advance past the 10s window -> baseline reserve recovers.
        clock.advance(Duration::from_secs(11));
        assert!(budget.try_withdraw_retry());
    }

    #[tokio::test]
    async fn retry_executor_recovers_transient_errors_and_aborts_immediately_on_permanent() {
        let cfg = RetryConfig {
            max_attempts: 4,
            backoff: BackoffPolicy::decorrelated(
                Duration::from_millis(2),
                Duration::from_millis(15),
            ),
            attempt_timeout: Some(Duration::from_secs(1)),
            total_deadline: Some(Duration::from_secs(5)),
            retry_on_timeout: true,
        };
        let exec = RetryExecutor::new(cfg).with_seed(7);

        let calls = AtomicU32::new(0);
        let outcome = exec
            .execute(
                None,
                |_| async {
                    let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if n < 3 {
                        Err("503 service unavailable")
                    } else {
                        Ok("recovered")
                    }
                },
                |_| RetryHint::Transient,
            )
            .await
            .expect("should recover on 3rd attempt");
        assert_eq!(outcome.value, "recovered");
        assert_eq!(outcome.attempts.len(), 3);

        let perm_calls = AtomicU32::new(0);
        let perm_err = exec
            .execute(
                None,
                |_| async {
                    perm_calls.fetch_add(1, Ordering::SeqCst);
                    Err::<(), _>("401 unauthorized")
                },
                |_| RetryHint::Permanent,
            )
            .await
            .unwrap_err();
        assert!(matches!(perm_err, RetryError::Permanent { attempt: 1, .. }));
        assert_eq!(perm_calls.load(Ordering::SeqCst), 1);
    }
}
