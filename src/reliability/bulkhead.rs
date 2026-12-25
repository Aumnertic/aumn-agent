//! Subagent & Tool Bulkhead Concurrency Limiter and Token/Byte/Turn Resource Budget Guard.
//!
//! Isolates foreground user turns, interactive coders, background workers, and periodic hooks
//! into dedicated concurrency compartments with bounded wait queues so background spikes can
//! never exhaust execution capacity needed by live user conversations.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

use super::{HealthGrade, ReliabilityClock, default_clock};

/// Configuration for a single bulkhead compartment (e.g. `"foreground"`, `"acp_coder"`, `"patrol"`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkheadPartitionConfig {
    /// Maximum concurrent in-flight executions permitted in this compartment (`>= 1`).
    pub max_concurrent: usize,
    /// Maximum callers allowed to wait in queue when all `max_concurrent` slots are busy (`0` = fail fast).
    pub max_queue_depth: usize,
    /// Maximum duration a queued caller will wait for a slot before shedding load.
    pub queue_timeout: Duration,
}

impl Default for BulkheadPartitionConfig {
    fn default() -> Self {
        Self {
            max_concurrent: 4,
            max_queue_depth: 16,
            queue_timeout: Duration::from_secs(15),
        }
    }
}

impl BulkheadPartitionConfig {
    pub fn new(max_concurrent: usize, max_queue_depth: usize, queue_timeout: Duration) -> Self {
        Self {
            max_concurrent,
            max_queue_depth,
            queue_timeout,
        }
    }

    pub fn sanitized(&self) -> Self {
        Self {
            max_concurrent: self.max_concurrent.clamp(1, 4096),
            max_queue_depth: self.max_queue_depth.min(16_384),
            queue_timeout: self.queue_timeout.max(Duration::from_millis(1)),
        }
    }
}

/// Error returned when a bulkhead compartment sheds or cancels an acquisition request.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum BulkheadAcquireError {
    #[error("bulkhead `{partition}` is full ({in_flight}/{max_concurrent} active, {queued}/{max_queue_depth} queued)")]
    QueueFull {
        partition: String,
        in_flight: usize,
        max_concurrent: usize,
        queued: usize,
        max_queue_depth: usize,
    },
    #[error("bulkhead `{partition}` wait timed out after {waited_ms}ms")]
    QueueTimeout {
        partition: String,
        waited_ms: u64,
    },
    #[error("bulkhead `{partition}` acquisition cancelled")]
    Cancelled {
        partition: String,
    },
    #[error("bulkhead `{partition}` is closed for shutdown")]
    Closed {
        partition: String,
    },
}

/// Telemetry snapshot of one bulkhead compartment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkheadPartitionSnapshot {
    pub partition: String,
    pub max_concurrent: usize,
    pub max_queue_depth: usize,
    pub in_flight: usize,
    pub queued: usize,
    pub available_slots: usize,
    pub utilization_ratio: f64,
    pub grade: HealthGrade,
    pub total_acquired: u64,
    pub total_rejected_full: u64,
    pub total_timed_out: u64,
    pub total_cancelled: u64,
}

#[derive(Debug)]
struct PartitionState {
    name: String,
    cfg: BulkheadPartitionConfig,
    semaphore: Arc<Semaphore>,
    in_flight: AtomicUsize,
    queued: AtomicUsize,
    total_acquired: AtomicU64,
    total_rejected_full: AtomicU64,
    total_timed_out: AtomicU64,
    total_cancelled: AtomicU64,
}

/// RAII bulkhead execution slot; dropping the permit (including on future cancellation or panic)
/// immediately releases the concurrency slot to the next queued waiter.
#[derive(Debug)]
pub struct BulkheadPermit {
    partition: Arc<PartitionState>,
    acquired_mono_ms: u64,
    clock: Arc<dyn ReliabilityClock>,
    _permit: OwnedSemaphorePermit,
}

impl BulkheadPermit {
    pub fn partition_name(&self) -> &str {
        &self.partition.name
    }

    pub fn held_duration(&self) -> Duration {
        Duration::from_millis(
            self.clock
                .monotonic_ms()
                .saturating_sub(self.acquired_mono_ms),
        )
    }
}

impl Drop for BulkheadPermit {
    fn drop(&mut self) {
        self.partition.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

struct QueueSlotGuard<'a>(&'a AtomicUsize);

impl Drop for QueueSlotGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Multi-partition bulkhead isolation pool separating workload classes (`foreground_chat`,
/// `assistant_worker`, `acp_coder`, `patrol`, `proactive_research`).
#[derive(Clone, Debug)]
pub struct BulkheadIsolationPool {
    default_cfg: BulkheadPartitionConfig,
    clock: Arc<dyn ReliabilityClock>,
    partitions: Arc<Mutex<HashMap<String, Arc<PartitionState>>>>,
}

impl Default for BulkheadIsolationPool {
    fn default() -> Self {
        let pool = Self::new(BulkheadPartitionConfig::default());
        pool.configure_partition(
            "foreground_chat",
            BulkheadPartitionConfig::new(8, 32, Duration::from_secs(30)),
        );
        pool.configure_partition(
            "assistant_worker",
            BulkheadPartitionConfig::new(4, 16, Duration::from_secs(20)),
        );
        pool.configure_partition(
            "acp_coder",
            BulkheadPartitionConfig::new(2, 8, Duration::from_secs(15)),
        );
        pool.configure_partition(
            "background_hook",
            BulkheadPartitionConfig::new(2, 8, Duration::from_secs(5)),
        );
        pool
    }
}

impl BulkheadIsolationPool {
    pub fn new(default_cfg: BulkheadPartitionConfig) -> Self {
        Self::with_clock(default_cfg, default_clock())
    }

    pub fn with_clock(
        default_cfg: BulkheadPartitionConfig,
        clock: Arc<dyn ReliabilityClock>,
    ) -> Self {
        Self {
            default_cfg: default_cfg.sanitized(),
            clock,
            partitions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Registers or replaces a named compartment configuration (applied to future acquisitions
    /// if not yet created).
    pub fn configure_partition(&self, name: &str, cfg: BulkheadPartitionConfig) {
        let cfg = cfg.sanitized();
        let mut map = self.partitions.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(name.to_owned()).or_insert_with(|| {
            Arc::new(PartitionState {
                name: name.to_owned(),
                semaphore: Arc::new(Semaphore::new(cfg.max_concurrent)),
                cfg,
                in_flight: AtomicUsize::new(0),
                queued: AtomicUsize::new(0),
                total_acquired: AtomicU64::new(0),
                total_rejected_full: AtomicU64::new(0),
                total_timed_out: AtomicU64::new(0),
                total_cancelled: AtomicU64::new(0),
            })
        });
    }

    fn get_partition(&self, name: &str) -> Arc<PartitionState> {
        let mut map = self.partitions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(found) = map.get(name) {
            return Arc::clone(found);
        }
        let cfg = self.default_cfg.clone();
        let created = Arc::new(PartitionState {
            name: name.to_owned(),
            semaphore: Arc::new(Semaphore::new(cfg.max_concurrent)),
            cfg,
            in_flight: AtomicUsize::new(0),
            queued: AtomicUsize::new(0),
            total_acquired: AtomicU64::new(0),
            total_rejected_full: AtomicU64::new(0),
            total_timed_out: AtomicU64::new(0),
            total_cancelled: AtomicU64::new(0),
        });
        map.insert(name.to_owned(), Arc::clone(&created));
        created
    }

    /// Non-blocking immediate slot acquisition; never enters the wait queue.
    pub fn try_acquire(&self, partition: &str) -> Result<BulkheadPermit, BulkheadAcquireError> {
        let part = self.get_partition(partition);
        if part.semaphore.is_closed() {
            return Err(BulkheadAcquireError::Closed {
                partition: part.name.clone(),
            });
        }
        match Arc::clone(&part.semaphore).try_acquire_owned() {
            Ok(permit) => {
                part.in_flight.fetch_add(1, Ordering::SeqCst);
                part.total_acquired.fetch_add(1, Ordering::SeqCst);
                Ok(BulkheadPermit {
                    partition: part,
                    acquired_mono_ms: self.clock.monotonic_ms(),
                    clock: Arc::clone(&self.clock),
                    _permit: permit,
                })
            }
            Err(_) => {
                part.total_rejected_full.fetch_add(1, Ordering::SeqCst);
                Err(BulkheadAcquireError::QueueFull {
                    partition: part.name.clone(),
                    in_flight: part.in_flight.load(Ordering::SeqCst),
                    max_concurrent: part.cfg.max_concurrent,
                    queued: part.queued.load(Ordering::SeqCst),
                    max_queue_depth: part.cfg.max_queue_depth,
                })
            }
        }
    }

    /// Acquires a slot in `partition`, waiting up to `cfg.queue_timeout` if queue space permits
    /// and aborting promptly if `cancel` triggers.
    pub async fn acquire_async(
        &self,
        partition: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<BulkheadPermit, BulkheadAcquireError> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(BulkheadAcquireError::Cancelled {
                partition: partition.to_owned(),
            });
        }
        let part = self.get_partition(partition);
        if part.semaphore.is_closed() {
            return Err(BulkheadAcquireError::Closed {
                partition: part.name.clone(),
            });
        }

        // Fast path: uncontended immediate slot without touching queue depth counters.
        if let Ok(permit) = Arc::clone(&part.semaphore).try_acquire_owned() {
            part.in_flight.fetch_add(1, Ordering::SeqCst);
            part.total_acquired.fetch_add(1, Ordering::SeqCst);
            return Ok(BulkheadPermit {
                partition: part,
                acquired_mono_ms: self.clock.monotonic_ms(),
                clock: Arc::clone(&self.clock),
                _permit: permit,
            });
        }

        // Reserve a bounded wait-queue ticket via CAS loop.
        let mut cur_q = part.queued.load(Ordering::SeqCst);
        loop {
            if cur_q >= part.cfg.max_queue_depth {
                part.total_rejected_full.fetch_add(1, Ordering::SeqCst);
                return Err(BulkheadAcquireError::QueueFull {
                    partition: part.name.clone(),
                    in_flight: part.in_flight.load(Ordering::SeqCst),
                    max_concurrent: part.cfg.max_concurrent,
                    queued: cur_q,
                    max_queue_depth: part.cfg.max_queue_depth,
                });
            }
            match part.queued.compare_exchange_weak(
                cur_q,
                cur_q + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(actual) => cur_q = actual,
            }
        }
        let _queue_guard = QueueSlotGuard(&part.queued);
        let wait_start_ms = self.clock.monotonic_ms();
        let sem = Arc::clone(&part.semaphore);
        let timeout = part.cfg.queue_timeout;

        let acquired = match cancel {
            Some(tok) => {
                tokio::select! {
                    biased;
                    () = tok.cancelled() => {
                        part.total_cancelled.fetch_add(1, Ordering::SeqCst);
                        return Err(BulkheadAcquireError::Cancelled { partition: part.name.clone() });
                    }
                    res = tokio::time::timeout(timeout, sem.acquire_owned()) => res,
                }
            }
            None => tokio::time::timeout(timeout, sem.acquire_owned()).await,
        };

        match acquired {
            Ok(Ok(permit)) => {
                part.in_flight.fetch_add(1, Ordering::SeqCst);
                part.total_acquired.fetch_add(1, Ordering::SeqCst);
                Ok(BulkheadPermit {
                    partition: Arc::clone(&part),
                    acquired_mono_ms: self.clock.monotonic_ms(),
                    clock: Arc::clone(&self.clock),
                    _permit: permit,
                })
            }
            Ok(Err(_)) => Err(BulkheadAcquireError::Closed {
                partition: part.name.clone(),
            }),
            Err(_) => {
                part.total_timed_out.fetch_add(1, Ordering::SeqCst);
                let waited_ms = self
                    .clock
                    .monotonic_ms()
                    .saturating_sub(wait_start_ms)
                    .max(u64::try_from(timeout.as_millis()).unwrap_or(1));
                Err(BulkheadAcquireError::QueueTimeout {
                    partition: part.name.clone(),
                    waited_ms,
                })
            }
        }
    }

    /// Closes all compartments during shutdown so newly arriving tasks reject cleanly with `Closed`.
    pub fn close_all(&self) {
        let parts: Vec<Arc<PartitionState>> = self
            .partitions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for p in parts {
            p.semaphore.close();
        }
    }

    pub fn partition_snapshot(&self, partition: &str) -> BulkheadPartitionSnapshot {
        let part = self.get_partition(partition);
        Self::snapshot_of(&part)
    }

    pub fn all_snapshots(&self) -> Vec<BulkheadPartitionSnapshot> {
        let parts: Vec<Arc<PartitionState>> = self
            .partitions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        let mut out: Vec<_> = parts.iter().map(|p| Self::snapshot_of(p)).collect();
        out.sort_by(|a, b| a.partition.cmp(&b.partition));
        out
    }

    fn snapshot_of(part: &PartitionState) -> BulkheadPartitionSnapshot {
        let in_flight = part.in_flight.load(Ordering::SeqCst);
        let queued = part.queued.load(Ordering::SeqCst);
        let max_c = part.cfg.max_concurrent.max(1);
        let ratio = (in_flight as f64) / (max_c as f64);
        let grade = if part.semaphore.is_closed()
            || (part.cfg.max_queue_depth > 0 && queued >= part.cfg.max_queue_depth)
        {
            HealthGrade::Tripped
        } else if in_flight >= max_c && queued > 0 {
            HealthGrade::Degraded
        } else {
            HealthGrade::Healthy
        };
        BulkheadPartitionSnapshot {
            partition: part.name.clone(),
            max_concurrent: part.cfg.max_concurrent,
            max_queue_depth: part.cfg.max_queue_depth,
            in_flight,
            queued,
            available_slots: part.semaphore.available_permits(),
            utilization_ratio: ratio.min(1.0),
            grade,
            total_acquired: part.total_acquired.load(Ordering::SeqCst),
            total_rejected_full: part.total_rejected_full.load(Ordering::SeqCst),
            total_timed_out: part.total_timed_out.load(Ordering::SeqCst),
            total_cancelled: part.total_cancelled.load(Ordering::SeqCst),
        }
    }
}

/// Multi-dimensional resource ceiling protecting the daemon against runaway subagent token loops,
/// memory/artifact output explosions, and excessive tool turns.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceQuotaLimits {
    pub max_tokens: u64,
    pub max_output_bytes: u64,
    pub max_tool_turns: u32,
    /// Soft warning watermark fraction in `(0.0, 1.0)` (default `0.80`).
    pub soft_warn_fraction: f64,
}

impl Default for ResourceQuotaLimits {
    fn default() -> Self {
        Self {
            max_tokens: 250_000,
            max_output_bytes: 16 * 1024 * 1024,
            max_tool_turns: 48,
            soft_warn_fraction: 0.80,
        }
    }
}

/// Verdict returned after charging tokens, output bytes, or tool turns to [`ResourceBudgetGuard`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BudgetVerdict {
    WithinBudget {
        remaining_tokens: u64,
        remaining_bytes: u64,
        remaining_turns: u32,
    },
    SoftWarning {
        dimension: String,
        used: u64,
        limit: u64,
    },
    Exceeded {
        dimension: String,
        used: u64,
        limit: u64,
    },
}

impl BudgetVerdict {
    pub fn is_exceeded(&self) -> bool {
        matches!(self, Self::Exceeded { .. })
    }
}

#[derive(Debug, Default)]
struct UsageCounters {
    tokens_used: u64,
    bytes_used: u64,
    turns_used: u32,
}

/// Thread-safe per-task or per-session resource budget tracker enforcing soft warnings and hard cutoffs.
#[derive(Clone, Debug)]
pub struct ResourceBudgetGuard {
    limits: ResourceQuotaLimits,
    usage: Arc<Mutex<UsageCounters>>,
}

impl ResourceBudgetGuard {
    pub fn new(mut limits: ResourceQuotaLimits) -> Self {
        limits.max_tokens = limits.max_tokens.max(1);
        limits.max_output_bytes = limits.max_output_bytes.max(1);
        limits.max_tool_turns = limits.max_tool_turns.max(1);
        limits.soft_warn_fraction = limits.soft_warn_fraction.clamp(0.1, 0.99);
        Self {
            limits,
            usage: Arc::new(Mutex::new(UsageCounters::default())),
        }
    }

    pub fn record_consumption(
        &self,
        add_tokens: u64,
        add_output_bytes: u64,
        add_turns: u32,
    ) -> BudgetVerdict {
        let mut u = self.usage.lock().unwrap_or_else(|e| e.into_inner());
        u.tokens_used = u.tokens_used.saturating_add(add_tokens);
        u.bytes_used = u.bytes_used.saturating_add(add_output_bytes);
        u.turns_used = u.turns_used.saturating_add(add_turns);
        self.evaluate_locked(&u)
    }

    pub fn check(&self) -> BudgetVerdict {
        let u = self.usage.lock().unwrap_or_else(|e| e.into_inner());
        self.evaluate_locked(&u)
    }

    pub fn usage_snapshot(&self) -> (u64, u64, u32) {
        let u = self.usage.lock().unwrap_or_else(|e| e.into_inner());
        (u.tokens_used, u.bytes_used, u.turns_used)
    }

    fn evaluate_locked(&self, u: &UsageCounters) -> BudgetVerdict {
        if u.tokens_used > self.limits.max_tokens {
            return BudgetVerdict::Exceeded {
                dimension: "tokens".into(),
                used: u.tokens_used,
                limit: self.limits.max_tokens,
            };
        }
        if u.bytes_used > self.limits.max_output_bytes {
            return BudgetVerdict::Exceeded {
                dimension: "output_bytes".into(),
                used: u.bytes_used,
                limit: self.limits.max_output_bytes,
            };
        }
        if u.turns_used > self.limits.max_tool_turns {
            return BudgetVerdict::Exceeded {
                dimension: "tool_turns".into(),
                used: u64::from(u.turns_used),
                limit: u64::from(self.limits.max_tool_turns),
            };
        }

        let wf = self.limits.soft_warn_fraction;
        let tok_warn = (self.limits.max_tokens as f64 * wf).ceil() as u64;
        if u.tokens_used >= tok_warn {
            return BudgetVerdict::SoftWarning {
                dimension: "tokens".into(),
                used: u.tokens_used,
                limit: self.limits.max_tokens,
            };
        }
        let byte_warn = (self.limits.max_output_bytes as f64 * wf).ceil() as u64;
        if u.bytes_used >= byte_warn {
            return BudgetVerdict::SoftWarning {
                dimension: "output_bytes".into(),
                used: u.bytes_used,
                limit: self.limits.max_output_bytes,
            };
        }
        let turn_warn = (f64::from(self.limits.max_tool_turns) * wf).ceil() as u32;
        if u.turns_used >= turn_warn {
            return BudgetVerdict::SoftWarning {
                dimension: "tool_turns".into(),
                used: u64::from(u.turns_used),
                limit: u64::from(self.limits.max_tool_turns),
            };
        }

        BudgetVerdict::WithinBudget {
            remaining_tokens: self.limits.max_tokens - u.tokens_used,
            remaining_bytes: self.limits.max_output_bytes - u.bytes_used,
            remaining_turns: self.limits.max_tool_turns - u.turns_used,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bulkhead_isolates_compartments_sheds_queue_overflow_and_releases_on_drop() {
        let pool = BulkheadIsolationPool::new(BulkheadPartitionConfig::new(
            1,
            1,
            Duration::from_millis(40),
        ));
        let p1 = pool.acquire_async("acp_coder", None).await.unwrap();

        // Foreground compartment stays completely unaffected while `acp_coder` is saturated!
        let fg = pool.try_acquire("foreground_chat").expect("foreground isolated");
        drop(fg);

        // Queue 1 waiter in `acp_coder`, and verify a 3rd caller is immediately shed with `QueueFull`.
        let pool_waiter = pool.clone();
        let waiter = tokio::spawn(async move { pool_waiter.acquire_async("acp_coder", None).await });
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(5)).await;

        let overflow = pool.acquire_async("acp_coder", None).await.unwrap_err();
        assert!(matches!(overflow, BulkheadAcquireError::QueueFull { .. }));

        // Dropping `p1` hands the slot directly to `waiter`!
        drop(p1);
        let p2 = waiter.await.unwrap().expect("queued waiter receives slot");
        assert_eq!(p2.partition_name(), "acp_coder");
        drop(p2);
        assert_eq!(pool.partition_snapshot("acp_coder").in_flight, 0);
    }

    #[test]
    fn resource_budget_guard_emits_soft_warning_then_hard_cutoff() {
        let guard = ResourceBudgetGuard::new(ResourceQuotaLimits {
            max_tokens: 1_000,
            max_output_bytes: 10_000,
            max_tool_turns: 10,
            soft_warn_fraction: 0.80,
        });
        assert!(matches!(
            guard.record_consumption(500, 100, 2),
            BudgetVerdict::WithinBudget { remaining_tokens: 500, .. }
        ));
        assert!(matches!(
            guard.record_consumption(350, 0, 1),
            BudgetVerdict::SoftWarning { ref dimension, .. } if dimension == "tokens"
        ));
        assert!(guard.record_consumption(200, 0, 1).is_exceeded());
    }
}
