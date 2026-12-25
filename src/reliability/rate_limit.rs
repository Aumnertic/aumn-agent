//! Rate-limiting primitives:
//! - [`TokenBucket`]: Sub-millisecond integer-scaled token bucket (zero floating-point drift)
//!   supporting `Retry-After` penalty freezes, burst capacities, and cancellable async waits.
//! - [`GcraLimiter`]: Generic Cell Rate Algorithm (Theoretical Arrival Time virtual scheduler)
//!   for smooth, low-jitter request pacing.
//! - [`AdaptiveRateLimiter`]: AIMD rate controller dynamically scaling throughput up on 2xx
//!   and down on HTTP 429 / 503 backpressure.
//! - [`HierarchicalRateLimiter`] & [`KeyedRateLimiter`]: Atomic multi-tier reservation with
//!   transactional token rollback and bounded idle-key eviction.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::{ReliabilityClock, default_clock};

/// Fixed-point sub-token scale (`1_000_000` micro-tokens = `1` whole token) eliminating
/// long-running IEEE-754 floating-point drift across weeks of daemon uptime.
const MICRO_TOKENS: u128 = 1_000_000;

/// Configuration for a [`TokenBucket`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenBucketConfig {
    /// Maximum burst capacity in whole tokens (`>= 1`).
    pub burst_capacity: u64,
    /// Sustained refill rate in tokens per second (`> 0.0`).
    pub refill_per_sec: f64,
    /// Initial tokens loaded on construction (`None` starts full at `burst_capacity`).
    pub initial_tokens: Option<u64>,
}

impl Default for TokenBucketConfig {
    fn default() -> Self {
        Self {
            burst_capacity: 30,
            refill_per_sec: 15.0,
            initial_tokens: None,
        }
    }
}

impl TokenBucketConfig {
    pub fn new(burst_capacity: u64, refill_per_sec: f64) -> Self {
        Self {
            burst_capacity,
            refill_per_sec,
            initial_tokens: None,
        }
    }

    pub fn sanitized(&self) -> Self {
        let cap = self.burst_capacity.clamp(1, 10_000_000);
        let rate = if self.refill_per_sec.is_finite() {
            self.refill_per_sec.clamp(0.001, 10_000_000.0)
        } else {
            1.0
        };
        let init = self.initial_tokens.map(|t| t.min(cap));
        Self {
            burst_capacity: cap,
            refill_per_sec: rate,
            initial_tokens: init,
        }
    }
}

/// Outcome of a non-blocking rate-limit check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RateLimitDecision {
    Allowed {
        remaining_tokens: u64,
    },
    Throttled {
        wait_duration: Duration,
        in_cooldown: bool,
    },
}

impl RateLimitDecision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed { .. })
    }

    pub fn wait_duration(&self) -> Duration {
        match self {
            Self::Allowed { .. } => Duration::ZERO,
            Self::Throttled { wait_duration, .. } => *wait_duration,
        }
    }
}

/// Telemetry snapshot of a [`TokenBucket`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenBucketSnapshot {
    pub available_tokens: u64,
    pub burst_capacity: u64,
    pub refill_per_sec: f64,
    pub in_cooldown: bool,
    pub cooldown_remaining_ms: u64,
    pub total_allowed: u64,
    pub total_throttled: u64,
    pub total_penalties: u64,
}

#[derive(Debug)]
struct BucketInner {
    micro_tokens: u128,
    max_micro_tokens: u128,
    /// Micro-tokens generated per second (`refill_per_sec * 1_000_000`).
    refill_micro_per_sec: u128,
    last_refill_ns: u64,
    cooldown_until_ns: u64,
    total_allowed: u64,
    total_throttled: u64,
    total_penalties: u64,
}

/// Drift-free fractional Token Bucket supporting `Retry-After` cooldowns and atomic refunds.
#[derive(Clone, Debug)]
pub struct TokenBucket {
    cfg: TokenBucketConfig,
    clock: Arc<dyn ReliabilityClock>,
    inner: Arc<Mutex<BucketInner>>,
}

impl TokenBucket {
    pub fn new(cfg: TokenBucketConfig) -> Self {
        Self::with_clock(cfg, default_clock())
    }

    pub fn with_clock(cfg: TokenBucketConfig, clock: Arc<dyn ReliabilityClock>) -> Self {
        let cfg = cfg.sanitized();
        let max_micro = u128::from(cfg.burst_capacity) * MICRO_TOKENS;
        let init_micro = u128::from(cfg.initial_tokens.unwrap_or(cfg.burst_capacity)) * MICRO_TOKENS;
        let rate_micro = ((cfg.refill_per_sec * (MICRO_TOKENS as f64)).round() as u128).max(1);
        let now_ns = clock.monotonic_nanos();
        Self {
            cfg,
            clock,
            inner: Arc::new(Mutex::new(BucketInner {
                micro_tokens: init_micro.min(max_micro),
                max_micro_tokens: max_micro,
                refill_micro_per_sec: rate_micro,
                last_refill_ns: now_ns,
                cooldown_until_ns: 0,
                total_allowed: 0,
                total_throttled: 0,
                total_penalties: 0,
            })),
        }
    }

    /// Attempts to consume `tokens` immediately without blocking.
    pub fn try_acquire(&self, tokens: u64) -> RateLimitDecision {
        let cost = tokens.max(1);
        let now_ns = self.clock.monotonic_nanos();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::refill_locked(&mut guard, now_ns);

        let cost_micro = u128::from(cost) * MICRO_TOKENS;
        if cost_micro > guard.max_micro_tokens {
            guard.total_throttled += 1;
            return RateLimitDecision::Throttled {
                wait_duration: Self::deficit_wait_duration(
                    cost_micro.saturating_sub(guard.micro_tokens),
                    guard.refill_micro_per_sec,
                ),
                in_cooldown: false,
            };
        }

        if now_ns < guard.cooldown_until_ns {
            guard.total_throttled += 1;
            let cooldown_wait = Duration::from_nanos(guard.cooldown_until_ns - now_ns);
            let deficit_wait = if guard.micro_tokens < cost_micro {
                Self::deficit_wait_duration(
                    cost_micro - guard.micro_tokens,
                    guard.refill_micro_per_sec,
                )
            } else {
                Duration::ZERO
            };
            return RateLimitDecision::Throttled {
                wait_duration: cooldown_wait.saturating_add(deficit_wait),
                in_cooldown: true,
            };
        }

        if guard.micro_tokens >= cost_micro {
            guard.micro_tokens -= cost_micro;
            guard.total_allowed += 1;
            RateLimitDecision::Allowed {
                remaining_tokens: (guard.micro_tokens / MICRO_TOKENS) as u64,
            }
        } else {
            guard.total_throttled += 1;
            let deficit = cost_micro - guard.micro_tokens;
            RateLimitDecision::Throttled {
                wait_duration: Self::deficit_wait_duration(deficit, guard.refill_micro_per_sec),
                in_cooldown: false,
            }
        }
    }

    /// Waits asynchronously until `tokens` can be acquired, `max_wait` would be exceeded, or
    /// `cancel` fires. Returns `true` if acquired.
    pub async fn acquire_async(
        &self,
        tokens: u64,
        max_wait: Option<Duration>,
        cancel: Option<&CancellationToken>,
    ) -> bool {
        let deadline = max_wait.map(|w| tokio::time::Instant::now() + w);
        loop {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return false;
            }
            match self.try_acquire(tokens) {
                RateLimitDecision::Allowed { .. } => return true,
                RateLimitDecision::Throttled { wait_duration, .. } => {
                    if let Some(dl) = deadline
                        && tokio::time::Instant::now() + wait_duration > dl
                    {
                        return false;
                    }
                    let step = wait_duration.max(Duration::from_millis(1));
                    match cancel {
                        Some(tok) => {
                            tokio::select! {
                                biased;
                                () = tok.cancelled() => return false,
                                () = tokio::time::sleep(step) => {}
                            }
                        }
                        None => tokio::time::sleep(step).await,
                    }
                }
            }
        }
    }

    /// Applies an upstream HTTP 429 `Retry-After` penalty: drains burst tokens and freezes
    /// new acquisitions for `retry_after` without advancing refills during the freeze.
    pub fn penalize_retry_after(&self, retry_after: Duration) {
        let now_ns = self.clock.monotonic_nanos();
        let penalty_ns = u64::try_from(retry_after.as_nanos()).unwrap_or(u64::MAX / 2);
        let until_ns = now_ns.saturating_add(penalty_ns);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.micro_tokens = 0;
        guard.cooldown_until_ns = guard.cooldown_until_ns.max(until_ns);
        guard.last_refill_ns = guard.cooldown_until_ns;
        guard.total_penalties += 1;
    }

    /// Refunds previously acquired `tokens` (used by [`HierarchicalRateLimiter`] when a downstream
    /// tier denies a multi-bucket reservation).
    pub fn refund(&self, tokens: u64) {
        let now_ns = self.clock.monotonic_nanos();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::refill_locked(&mut guard, now_ns);
        let add_micro = u128::from(tokens) * MICRO_TOKENS;
        guard.micro_tokens = guard.micro_tokens.saturating_add(add_micro).min(guard.max_micro_tokens);
    }

    /// Dynamically updates sustained refill rate and burst capacity while preserving fill ratio.
    pub fn reconfigure(&self, burst_capacity: u64, refill_per_sec: f64) {
        let now_ns = self.clock.monotonic_nanos();
        let cap = burst_capacity.clamp(1, 10_000_000);
        let rate = if refill_per_sec.is_finite() {
            refill_per_sec.clamp(0.001, 10_000_000.0)
        } else {
            self.cfg.refill_per_sec
        };
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::refill_locked(&mut guard, now_ns);
        guard.max_micro_tokens = u128::from(cap) * MICRO_TOKENS;
        guard.micro_tokens = guard.micro_tokens.min(guard.max_micro_tokens);
        guard.refill_micro_per_sec = ((rate * (MICRO_TOKENS as f64)).round() as u128).max(1);
    }

    pub fn snapshot(&self) -> TokenBucketSnapshot {
        let now_ns = self.clock.monotonic_nanos();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::refill_locked(&mut guard, now_ns);
        let in_cooldown = now_ns < guard.cooldown_until_ns;
        let cooldown_remaining_ms = if in_cooldown {
            (guard.cooldown_until_ns - now_ns).div_ceil(1_000_000)
        } else {
            0
        };
        TokenBucketSnapshot {
            available_tokens: (guard.micro_tokens / MICRO_TOKENS) as u64,
            burst_capacity: (guard.max_micro_tokens / MICRO_TOKENS) as u64,
            refill_per_sec: (guard.refill_micro_per_sec as f64) / (MICRO_TOKENS as f64),
            in_cooldown,
            cooldown_remaining_ms,
            total_allowed: guard.total_allowed,
            total_throttled: guard.total_throttled,
            total_penalties: guard.total_penalties,
        }
    }

    fn refill_locked(guard: &mut BucketInner, now_ns: u64) {
        if now_ns <= guard.last_refill_ns {
            return;
        }
        let delta_ns = u128::from(now_ns - guard.last_refill_ns);
        let generated = (delta_ns * guard.refill_micro_per_sec) / 1_000_000_000u128;
        if generated > 0 {
            guard.micro_tokens = guard
                .micro_tokens
                .saturating_add(generated)
                .min(guard.max_micro_tokens);
            // Advance `last_refill_ns` by the exact nanoseconds consumed to preserve sub-micro-token remainder!
            let consumed_ns = ((generated * 1_000_000_000u128) / guard.refill_micro_per_sec) as u64;
            guard.last_refill_ns = guard.last_refill_ns.saturating_add(consumed_ns).min(now_ns);
        }
    }

    fn deficit_wait_duration(deficit_micro: u128, refill_micro_per_sec: u128) -> Duration {
        let wait_ns = (deficit_micro * 1_000_000_000u128).div_ceil(refill_micro_per_sec.max(1));
        let clamped_ns = u64::try_from(wait_ns).unwrap_or(u64::MAX);
        Duration::from_nanos(clamped_ns.max(1))
    }
}

/// Configuration for [`GcraLimiter`] (Generic Cell Rate Algorithm / Leaky-Bucket TAT).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GcraConfig {
    /// Emission interval `T` between consecutive cells at steady state (`1 / rate`).
    pub emission_interval: Duration,
    /// Burst tolerance `tau` (`max_burst - 1` extra cells permitted back-to-back).
    pub burst_tolerance: Duration,
}

impl GcraConfig {
    pub fn from_rate_and_burst(rate_per_sec: f64, max_burst: u64) -> Self {
        let r = if rate_per_sec.is_finite() { rate_per_sec.clamp(0.001, 1_000_000.0) } else { 1.0 };
        let t_ns = ((1_000_000_000.0 / r).round() as u64).max(1);
        Self {
            emission_interval: Duration::from_nanos(t_ns),
            burst_tolerance: Duration::from_nanos(t_ns.saturating_mul(max_burst.saturating_sub(1))),
        }
    }
}

/// Result of a [`GcraLimiter`] cell conformance check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcraDecision {
    pub allowed: bool,
    pub retry_after: Duration,
    pub remaining_burst_allowance: Duration,
}

/// Generic Cell Rate Algorithm (GCRA) virtual-scheduling rate limiter.
#[derive(Clone, Debug)]
pub struct GcraLimiter {
    emission_ns: u64,
    tolerance_ns: u64,
    clock: Arc<dyn ReliabilityClock>,
    tat_ns: Arc<Mutex<u64>>,
}

impl GcraLimiter {
    pub fn new(cfg: GcraConfig) -> Self {
        Self::with_clock(cfg, default_clock())
    }

    pub fn with_clock(cfg: GcraConfig, clock: Arc<dyn ReliabilityClock>) -> Self {
        let emission_ns = u64::try_from(cfg.emission_interval.as_nanos()).unwrap_or(u64::MAX).max(1);
        let tolerance_ns = u64::try_from(cfg.burst_tolerance.as_nanos()).unwrap_or(u64::MAX);
        Self { emission_ns, tolerance_ns, clock, tat_ns: Arc::new(Mutex::new(0)) }
    }

    pub fn check_and_record(&self, cells: u64) -> GcraDecision {
        let n = cells.max(1);
        let now_ns = self.clock.monotonic_nanos();
        let increment = self.emission_ns.saturating_mul(n);
        let mut tat = self.tat_ns.lock().unwrap_or_else(|e| e.into_inner());
        let new_tat = (*tat).max(now_ns).saturating_add(increment);
        let max_backlog = self.emission_ns.saturating_add(self.tolerance_ns);
        let allow_at = new_tat.saturating_sub(max_backlog);

        if now_ns >= allow_at {
            *tat = new_tat;
            let used = new_tat.saturating_sub(now_ns);
            GcraDecision {
                allowed: true,
                retry_after: Duration::ZERO,
                remaining_burst_allowance: Duration::from_nanos(max_backlog.saturating_sub(used)),
            }
        } else {
            GcraDecision {
                allowed: false,
                retry_after: Duration::from_nanos(allow_at - now_ns),
                remaining_burst_allowance: Duration::ZERO,
            }
        }
    }
}

/// Configuration for AIMD (Additive-Increase / Multiplicative-Decrease) [`AdaptiveRateLimiter`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdaptiveRateConfig {
    pub initial_rate_per_sec: f64,
    pub min_rate_per_sec: f64,
    pub max_rate_per_sec: f64,
    pub additive_increase_per_window: f64,
    pub multiplicative_decrease_factor: f64,
    pub successes_per_increase: u32,
    pub burst_seconds: f64,
}

impl Default for AdaptiveRateConfig {
    fn default() -> Self {
        Self {
            initial_rate_per_sec: 10.0,
            min_rate_per_sec: 0.5,
            max_rate_per_sec: 50.0,
            additive_increase_per_window: 1.0,
            multiplicative_decrease_factor: 0.5,
            successes_per_increase: 20,
            burst_seconds: 2.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdaptiveRateSnapshot {
    pub current_rate_per_sec: f64,
    pub min_rate_per_sec: f64,
    pub max_rate_per_sec: f64,
    pub streak_successes: u32,
    pub throttle_events: u64,
    pub bucket: TokenBucketSnapshot,
}

#[derive(Debug)]
struct AdaptiveInner {
    current_rate: f64,
    streak_successes: u32,
    throttle_events: u64,
}

/// AIMD adaptive rate controller wrapping a [`TokenBucket`] reacting to 2xx streaks and 429/503s.
#[derive(Clone, Debug)]
pub struct AdaptiveRateLimiter {
    cfg: AdaptiveRateConfig,
    bucket: TokenBucket,
    state: Arc<Mutex<AdaptiveInner>>,
}

impl AdaptiveRateLimiter {
    pub fn new(cfg: AdaptiveRateConfig) -> Self {
        Self::with_clock(cfg, default_clock())
    }

    pub fn with_clock(cfg: AdaptiveRateConfig, clock: Arc<dyn ReliabilityClock>) -> Self {
        let min_r = cfg.min_rate_per_sec.clamp(0.01, 100_000.0);
        let max_r = cfg.max_rate_per_sec.max(min_r);
        let init_r = cfg.initial_rate_per_sec.clamp(min_r, max_r);
        let burst_s = cfg.burst_seconds.clamp(0.25, 60.0);
        let burst_cap = ((init_r * burst_s).ceil() as u64).max(1);
        let sanitized = AdaptiveRateConfig {
            initial_rate_per_sec: init_r,
            min_rate_per_sec: min_r,
            max_rate_per_sec: max_r,
            additive_increase_per_window: cfg.additive_increase_per_window.clamp(0.01, 1000.0),
            multiplicative_decrease_factor: cfg.multiplicative_decrease_factor.clamp(0.1, 0.95),
            successes_per_increase: cfg.successes_per_increase.max(1),
            burst_seconds: burst_s,
        };
        let bucket = TokenBucket::with_clock(TokenBucketConfig::new(burst_cap, init_r), clock);
        Self {
            cfg: sanitized,
            bucket,
            state: Arc::new(Mutex::new(AdaptiveInner { current_rate: init_r, streak_successes: 0, throttle_events: 0 })),
        }
    }

    pub fn try_acquire(&self, tokens: u64) -> RateLimitDecision {
        self.bucket.try_acquire(tokens)
    }

    pub fn on_success(&self) {
        let new_rate = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.streak_successes = guard.streak_successes.saturating_add(1);
            if guard.streak_successes >= self.cfg.successes_per_increase {
                guard.streak_successes = 0;
                let updated = (guard.current_rate + self.cfg.additive_increase_per_window)
                    .min(self.cfg.max_rate_per_sec);
                ((updated - guard.current_rate).abs() > f64::EPSILON).then(|| {
                    guard.current_rate = updated;
                    updated
                })
            } else {
                None
            }
        };
        if let Some(r) = new_rate {
            self.bucket.reconfigure(((r * self.cfg.burst_seconds).ceil() as u64).max(1), r);
        }
    }

    pub fn on_throttled(&self, retry_after: Option<Duration>) {
        let new_rate = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.streak_successes = 0;
            guard.throttle_events += 1;
            let decreased = (guard.current_rate * self.cfg.multiplicative_decrease_factor)
                .max(self.cfg.min_rate_per_sec);
            guard.current_rate = decreased;
            decreased
        };
        self.bucket.reconfigure(((new_rate * self.cfg.burst_seconds).ceil() as u64).max(1), new_rate);
        if let Some(wait) = retry_after {
            self.bucket.penalize_retry_after(wait);
        }
    }

    pub fn snapshot(&self) -> AdaptiveRateSnapshot {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        AdaptiveRateSnapshot {
            current_rate_per_sec: guard.current_rate,
            min_rate_per_sec: self.cfg.min_rate_per_sec,
            max_rate_per_sec: self.cfg.max_rate_per_sec,
            streak_successes: guard.streak_successes,
            throttle_events: guard.throttle_events,
            bucket: self.bucket.snapshot(),
        }
    }
}

/// Multi-tier atomic rate limiter rolling back outer tiers if any inner tier throttles.
#[derive(Clone, Debug)]
pub struct HierarchicalRateLimiter {
    tiers: Vec<TokenBucket>,
}

impl HierarchicalRateLimiter {
    pub fn new(tiers: Vec<TokenBucket>) -> Self {
        Self { tiers }
    }

    pub fn try_acquire(&self, tokens: u64) -> RateLimitDecision {
        let cost = tokens.max(1);
        let mut min_rem = u64::MAX;
        for (idx, tier) in self.tiers.iter().enumerate() {
            match tier.try_acquire(cost) {
                RateLimitDecision::Allowed { remaining_tokens } => min_rem = min_rem.min(remaining_tokens),
                throttled @ RateLimitDecision::Throttled { .. } => {
                    for acquired in &self.tiers[..idx] {
                        acquired.refund(cost);
                    }
                    return throttled;
                }
            }
        }
        RateLimitDecision::Allowed { remaining_tokens: if min_rem == u64::MAX { 0 } else { min_rem } }
    }
}

#[derive(Debug)]
struct KeyedBucketEntry {
    bucket: TokenBucket,
    last_touch_ms: u64,
}

/// Multi-tenant keyed rate limiter paired with optional global [`TokenBucket`] and idle TTL eviction.
#[derive(Clone, Debug)]
pub struct KeyedRateLimiter<K: Eq + Hash + Clone> {
    per_key_cfg: TokenBucketConfig,
    global: Option<TokenBucket>,
    clock: Arc<dyn ReliabilityClock>,
    max_keys: usize,
    idle_ttl_ms: u64,
    buckets: Arc<Mutex<HashMap<K, KeyedBucketEntry>>>,
}

impl<K: Eq + Hash + Clone> KeyedRateLimiter<K> {
    pub fn new(per_key_cfg: TokenBucketConfig, global: Option<TokenBucket>) -> Self {
        Self::with_clock(per_key_cfg, global, default_clock(), 2048, Duration::from_secs(1800))
    }

    pub fn with_clock(
        per_key_cfg: TokenBucketConfig,
        global: Option<TokenBucket>,
        clock: Arc<dyn ReliabilityClock>,
        max_keys: usize,
        idle_ttl: Duration,
    ) -> Self {
        let ttl_ms = u64::try_from(idle_ttl.as_millis()).unwrap_or(1_800_000).max(1_000);
        Self {
            per_key_cfg: per_key_cfg.sanitized(),
            global,
            clock,
            max_keys: max_keys.max(16),
            idle_ttl_ms: ttl_ms,
            buckets: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn try_acquire(&self, key: &K, tokens: u64) -> RateLimitDecision {
        let key_bucket = self.bucket_for(key);
        match &self.global {
            Some(g) => HierarchicalRateLimiter::new(vec![g.clone(), key_bucket]).try_acquire(tokens),
            None => key_bucket.try_acquire(tokens),
        }
    }

    pub fn penalize_key(&self, key: &K, retry_after: Duration) {
        self.bucket_for(key).penalize_retry_after(retry_after);
    }

    pub fn active_keys(&self) -> usize {
        self.buckets.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn evict_idle(&self) -> usize {
        let now_ms = self.clock.monotonic_ms();
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        self.evict_idle_locked(&mut map, now_ms)
    }

    fn bucket_for(&self, key: &K) -> TokenBucket {
        let now_ms = self.clock.monotonic_ms();
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(key) {
            entry.last_touch_ms = now_ms;
            return entry.bucket.clone();
        }
        if map.len() >= self.max_keys {
            self.evict_idle_locked(&mut map, now_ms);
            if map.len() >= self.max_keys
                && let Some(oldest_key) = map
                    .iter()
                    .filter(|(_, v)| !v.bucket.snapshot().in_cooldown)
                    .min_by_key(|(_, v)| v.last_touch_ms)
                    .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }
        let bucket = TokenBucket::with_clock(self.per_key_cfg.clone(), Arc::clone(&self.clock));
        map.insert(key.clone(), KeyedBucketEntry { bucket: bucket.clone(), last_touch_ms: now_ms });
        bucket
    }

    fn evict_idle_locked(&self, map: &mut HashMap<K, KeyedBucketEntry>, now_ms: u64) -> usize {
        let before = map.len();
        let ttl = self.idle_ttl_ms;
        map.retain(|_, entry| {
            now_ms.saturating_sub(entry.last_touch_ms) < ttl || entry.bucket.snapshot().in_cooldown
        });
        before - map.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reliability::ManualClock;

    #[test]
    fn token_bucket_refills_without_drift_and_enforces_retry_after_penalty() {
        let clock = Arc::new(ManualClock::new(1_700_000_000_000));
        let bucket = TokenBucket::with_clock(TokenBucketConfig::new(5, 2.0), clock.clone());

        assert!(bucket.try_acquire(5).is_allowed());
        let throttled = bucket.try_acquire(1);
        assert!(!throttled.is_allowed());
        assert_eq!(throttled.wait_duration(), Duration::from_millis(500));

        // 250ms * 2 = 500ms -> exactly 1 token generated with zero fractional loss.
        clock.advance_ms(250);
        assert!(!bucket.try_acquire(1).is_allowed());
        clock.advance_ms(250);
        assert!(bucket.try_acquire(1).is_allowed());

        // Apply HTTP 429 Retry-After 3s freeze.
        bucket.penalize_retry_after(Duration::from_secs(3));
        clock.advance(Duration::from_secs(2));
        match bucket.try_acquire(1) {
            RateLimitDecision::Throttled {
                in_cooldown: true, ..
            } => {}
            other => panic!("expected cooldown throttle, got {other:?}"),
        }
        clock.advance(Duration::from_millis(1500));
        assert!(bucket.try_acquire(1).is_allowed());
    }

    #[test]
    fn gcra_aimd_and_keyed_hierarchical_rollback_work_accurately() {
        let clock = Arc::new(ManualClock::new(1_700_000_000_000));

        // 1) GCRA: 10 req/s (100ms interval), burst 3 (200ms tolerance).
        let gcra = GcraLimiter::with_clock(GcraConfig::from_rate_and_burst(10.0, 3), clock.clone());
        assert!(gcra.check_and_record(1).allowed);
        assert!(gcra.check_and_record(1).allowed);
        assert!(gcra.check_and_record(1).allowed);
        let denied = gcra.check_and_record(1);
        assert!(!denied.allowed);
        assert_eq!(denied.retry_after, Duration::from_millis(100));

        // 2) Hierarchical rollback via KeyedRateLimiter: if per-chat throttles, global token MUST NOT leak!
        let global = TokenBucket::with_clock(TokenBucketConfig::new(10, 10.0), clock.clone());
        let keyed = KeyedRateLimiter::with_clock(
            TokenBucketConfig::new(1, 1.0),
            Some(global.clone()),
            clock.clone(),
            64,
            Duration::from_secs(60),
        );
        assert!(keyed.try_acquire(&"chat-a", 1).is_allowed());
        assert_eq!(global.snapshot().available_tokens, 9);
        // Second immediate send to `"chat-a"` throttles on per-chat bucket -> global stays at 9!
        assert!(!keyed.try_acquire(&"chat-a", 1).is_allowed());
        assert_eq!(global.snapshot().available_tokens, 9);

        // 3) AIMD adaptive rate adjustment.
        let aimd = AdaptiveRateLimiter::with_clock(
            AdaptiveRateConfig {
                initial_rate_per_sec: 10.0,
                min_rate_per_sec: 2.0,
                max_rate_per_sec: 20.0,
                additive_increase_per_window: 2.0,
                multiplicative_decrease_factor: 0.5,
                successes_per_increase: 3,
                burst_seconds: 1.0,
            },
            clock,
        );
        for _ in 0..3 {
            aimd.on_success();
        }
        assert_eq!(aimd.snapshot().current_rate_per_sec, 12.0);
        aimd.on_throttled(Some(Duration::from_secs(2)));
        assert_eq!(aimd.snapshot().current_rate_per_sec, 6.0);
        assert!(aimd.snapshot().bucket.in_cooldown);
    }
}
